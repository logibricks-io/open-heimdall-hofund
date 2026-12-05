use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use hofund_config::Config;
use hofund_control_proto::{Quota, QuotaKind};
use hofund_plugin_api::{PlanCard, PlanQuery, PlanSupport, PlanWindow, PluginError};
use hofund_router::quota::QuotaStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{Job, record};
use crate::runtime::Runtime;
use crate::{RegistryAdapter, provider_keys};

fn config(text: &str) -> Config {
    hofund_config::load(text).expect("config")
}

fn runtime(dir: &Path, config: &Config) -> Arc<Runtime> {
    let runtime = Runtime::new(Arc::new(RegistryAdapter), &dir.join("hofund.toml"), Some(0));
    runtime.initial_snapshot(config, None).expect("snapshot");
    runtime
}

fn kimi_config(url: &str, fail: bool) -> Config {
    let extra = if fail {
        "[[providers.keys]]\nkey = \"second\"\nname = \"two\"\n"
    } else {
        ""
    };
    config(&format!(
        "[[providers]]\nid = \"kimi\"\npreset = \"kimi-code\"\napi_key = \"first\"\nkey_name = \"one\"\n\
         [providers.options]\nplan_quota_url = \"{url}\"\n{extra}\
         [[routes]]\nmodel = \"demo\"\nupstreams = [\"kimi\"]\n"
    ))
}

fn kimi_body(used: f64) -> String {
    format!(
        "{{\"usages\":{{\"limit_5h\":{{\"used_ratio\":{},\"reset_time\":\"2099-01-15T00:00:00Z\"}},\"limit_month_total\":{{\"used_ratio\":0.4,\"reset_time\":\"2099-12-01T00:00:00Z\"}}}}}}",
        used / 100.0
    )
}

#[tokio::test]
async fn p11_plan_windows_feed_cache_history_and_router_allowances() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/usages"))
        .respond_with(ResponseTemplate::new(200).set_body_string(kimi_body(49.0)))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().expect("dir");
    let config = kimi_config(&format!("{}/usages", server.uri()), true);
    let runtime = runtime(dir.path(), &config);
    let (kept, _) = runtime.quota_report(true).await;
    assert!(kept.is_empty());
    assert!(
        server
            .received_requests()
            .await
            .expect("requests")
            .is_empty()
    );

    let (cards, _) = runtime.quota_report(false).await;
    assert_eq!(cards.len(), 2);
    assert!(cards.iter().all(|card| card.kind == QuotaKind::Plan));
    assert!(cards.iter().all(|card| card.windows.len() == 2));
    assert_eq!(cards[0].windows[1].name, "Month");
    assert_eq!(cards[0].windows[1].used, 40.0);
    let first = provider_keys::key_id("first");
    let second = provider_keys::key_id("second");
    assert_eq!(cards[0].member, format!("kimi#{first}"));
    assert_eq!(cards[1].member, format!("kimi#{second}"));
    assert_eq!(cards[1].alias, "two");

    let now = runtime.quota_now();
    let allowances = runtime.quota_allowances();
    assert_eq!(allowances.len(), 2);
    assert_eq!(allowances[0].member, format!("kimi#{first}"));
    assert_eq!(allowances[1].member, format!("kimi#{second}"));
    assert_eq!(allowances[1].used_for_routing("demo", now), 49.0);
    assert_eq!(allowances[1].windows[1].name, "Month");
    let history = runtime.quota_histories(None, Some("kimi"), None);
    assert_eq!(history.len(), 2);
    assert!(history.iter().all(|entry| entry.lines.len() == 2));
    let kept = runtime.quota_report(true).await.0;
    assert_eq!(kept.len(), 2);
    assert_eq!(server.received_requests().await.expect("requests").len(), 2);
}

#[tokio::test]
async fn p12_per_key_plan_and_failed_read_keep_the_last_card() {
    let server = MockServer::start().await;
    let limited = Arc::new(AtomicBool::new(false));
    let failing = Arc::clone(&limited);
    Mock::given(method("GET"))
        .and(path("/api/monitor/usage/quota/limit"))
        .respond_with(move |request: &wiremock::Request| {
            let authorization = request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            if failing.load(Ordering::SeqCst) && authorization == "second" {
                return ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "code": 1302, "msg": "too busy", "success": false
                }));
            }
            let used = if authorization == "second" { 90 } else { 20 };
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 200, "success": true,
                "data": {"level": "pro", "limits": [
                    {"type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": used, "nextResetTime": 4_102_444_800_000_i64}
                ]}
            }))
        })
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().expect("dir");
    let config = config(&format!(
        "[[providers]]\nid = \"glm\"\npreset = \"zhipu\"\napi_key = \"first\"\nkey_name = \"one\"\nkey_plan = \"api\"\n\
         [providers.options]\nregion = \"api\"\nplan_quota_url = \"{}/api/monitor/usage/quota/limit\"\n\
         [[providers.keys]]\nkey = \"second\"\nname = \"two\"\nplan = \"coding\"\n\
         [[routes]]\nmodel = \"demo\"\nupstreams = [\"glm\"]\n",
        server.uri()
    ));
    let runtime = runtime(dir.path(), &config);
    let cards = runtime.quota_report(false).await.0;
    assert_eq!(cards.len(), 2);
    assert_eq!(cards[0].windows[0].used, 20.0);
    assert_eq!(cards[1].windows[0].used, 90.0);
    assert_eq!(
        cards[1].member,
        format!("glm#{}", provider_keys::key_id("second"))
    );

    limited.store(true, Ordering::SeqCst);
    let cards = runtime.quota_report(false).await.0;
    assert_eq!(cards.len(), 2);
    assert!(cards[1].as_of.is_some());
    assert_eq!(cards[1].windows[0].used, 90.0);
    assert!(cards[1].error.is_empty());
    let before = server.received_requests().await.expect("requests").len();
    let kept = runtime.quota_report(true).await.0;
    assert_eq!(kept.len(), 2);
    assert_eq!(
        server.received_requests().await.expect("requests").len(),
        before
    );
}

#[tokio::test]
async fn p13_many_plan_keys_read_eight_at_a_time() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let active = Arc::new(AtomicUsize::new(0));
    let maximum = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let server = {
        let active = Arc::clone(&active);
        let maximum = Arc::clone(&maximum);
        let calls = Arc::clone(&calls);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let active = Arc::clone(&active);
                let maximum = Arc::clone(&maximum);
                let calls = Arc::clone(&calls);
                tokio::spawn(async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    maximum.fetch_max(now, Ordering::SeqCst);
                    calls.fetch_add(1, Ordering::SeqCst);
                    let mut request = Vec::new();
                    let mut buffer = [0_u8; 2048];
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        let Ok(read) = socket.read(&mut buffer).await else {
                            break;
                        };
                        if read == 0 {
                            break;
                        }
                        request.extend_from_slice(&buffer[..read]);
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    let body = br#"{"usages":{"limit_5h":{"used_ratio":0.5}}}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(body).await;
                    let _ = socket.shutdown().await;
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        })
    };
    let url = format!("http://{address}/usages");
    let mut text = format!(
        "[[providers]]\nid = \"kimi\"\npreset = \"kimi-code\"\napi_key = \"key-0\"\n[providers.options]\nplan_quota_url = \"{url}\"\n"
    );
    for index in 1..31 {
        text.push_str(&format!("[[providers.keys]]\nkey = \"key-{index}\"\n"));
    }
    text.push_str("[[routes]]\nmodel = \"demo\"\nupstreams = [\"kimi\"]\n");
    let dir = tempfile::tempdir().expect("dir");
    let runtime = runtime(dir.path(), &config(&text));
    let cards = runtime.quota_report(false).await.0;
    server.abort();
    assert_eq!(cards.len(), 31);
    assert_eq!(calls.load(Ordering::SeqCst), 31);
    assert!(
        maximum.load(Ordering::SeqCst) <= 8,
        "too many at once: {}",
        maximum.load(Ordering::SeqCst)
    );
}

const fn d308_region(id: &'static str, root: &'static str) -> crate::registry::CompiledRegion {
    crate::registry::CompiledRegion {
        id,
        name: id,
        chat: root,
        responses: "",
        anthropic: root,
        decide: "",
        lists: false,
        keys_url: "",
        website: "",
        site_host: "",
        catalog: "",
        models: None,
        embeddings: &[],
        drawers: &[],
        videos: &[],
    }
}

static D308_REGIONS: &[crate::registry::CompiledRegion] = &[
    d308_region("metered", "https://metered.example.test/v1"),
    d308_region("limited", "https://limited.example.test/v1"),
];
static D308_PRESET: crate::CompiledPreset = crate::CompiledPreset {
    id: "mixed",
    plugin: "test",
    name: "Mixed",
    kind: "relay",
    short: "",
    note: "",
    catalog: "",
    website: "",
    keys_url: "",
    site_host: "",
    key_hint: "",
    no_key: false,
    no_list: false,
    options_base: false,
    hosts: false,
    only: "",
    models: &[],
    header_hints: &[],
    endpoint: "",
    endpoint_hint: "",
    endpoint_needed: "",
    region_label: "",
    decide: "",
    chat: "",
    responses: "",
    anthropic: "",
    generative: "",
    realtime: "",
    config: &[],
    regions: D308_REGIONS,
    zero_price_free: false,
};

struct D308Registry {
    queries: Arc<std::sync::Mutex<Vec<PlanQuery>>>,
}

impl crate::DaemonRegistry for D308Registry {
    fn factory(&self, id: &str) -> Option<Arc<dyn hofund_plugin_api::DynUpstreamFactory>> {
        RegistryAdapter.factory(id)
    }

    fn is_kernel_factory(&self, id: &str) -> bool {
        RegistryAdapter.is_kernel_factory(id)
    }

    fn builtin_factory_ids(&self) -> &'static [&'static str] {
        RegistryAdapter.builtin_factory_ids()
    }

    fn builtin_protocols(&self) -> Vec<hofund_plugin_api::ProtocolId> {
        RegistryAdapter.builtin_protocols()
    }

    fn find_preset(
        &self,
        id: &str,
    ) -> Option<(&'static crate::CompiledPreset, Option<&'static str>)> {
        (id == "mixed").then_some((&D308_PRESET, Some("metered")))
    }

    fn agents(&self) -> &'static [&'static hofund_plugin_api::AgentDescription] {
        &[]
    }

    fn surfaces(&self) -> Vec<Arc<dyn hofund_plugin_api::InboundSurface>> {
        Vec::new()
    }

    fn plan_quota(&self) -> Option<Arc<dyn hofund_plugin_api::PlanQuota>> {
        struct Reader {
            queries: Arc<std::sync::Mutex<Vec<PlanQuery>>>,
        }

        #[async_trait::async_trait]
        impl hofund_plugin_api::PlanQuota for Reader {
            fn support(&self, _query: &PlanQuery) -> PlanSupport {
                PlanSupport::Certain
            }

            async fn read(
                &self,
                query: &PlanQuery,
                _host: &hofund_plugin_api::HostContext,
            ) -> Result<Vec<PlanCard>, PluginError> {
                self.queries.lock().expect("queries").push(query.clone());
                Ok(Vec::new())
            }
        }

        Some(Arc::new(Reader {
            queries: Arc::clone(&self.queries),
        }))
    }
}

#[tokio::test]
async fn d308_plan_queries_include_every_enabled_key_endpoint() {
    let config = config(
        "[[providers]]\nid = \"mixed\"\npreset = \"mixed\"\napi_key = \"first\"\nkey_plan = \"metered\"\n\
         [[providers.keys]]\nkey = \"second\"\nplan = \"metered\"\n\
         [[providers.keys]]\nkey = \"third\"\nplan = \"limited\"\n\
         [[providers.keys]]\nkey = \"disabled\"\nplan = \"limited\"\non = false\n\
         [[routes]]\nmodel = \"demo\"\nupstreams = [\"mixed\"]\n",
    );
    let dir = tempfile::tempdir().expect("dir");
    let queries = Arc::new(std::sync::Mutex::new(Vec::new()));
    let registry: Arc<dyn crate::DaemonRegistry> = Arc::new(D308Registry {
        queries: Arc::clone(&queries),
    });
    let quotas = Arc::new(QuotaStore::new(dir.path()));
    super::poll_provider(
        &config,
        &dir.path().join("hofund.toml"),
        Some(0),
        &registry,
        &quotas,
        "mixed",
        None,
    )
    .await;

    let queries = queries.lock().expect("queries");
    assert_eq!(queries.len(), 3);
    let provider_bases = [
        "https://metered.example.test/v1",
        "https://metered.example.test/v1",
        "https://metered.example.test/v1",
        "https://metered.example.test/v1",
        "https://limited.example.test/v1",
        "https://limited.example.test/v1",
    ];
    let expected = [
        ("first", "https://metered.example.test/v1", true),
        ("second", "https://metered.example.test/v1", true),
        ("third", "https://limited.example.test/v1", false),
    ];
    for (key, base, shared_plan) in expected {
        let query = queries
            .iter()
            .find(|query| query.api_key() == key)
            .expect("enabled key query");
        assert_eq!(query.bases(), [base, base]);
        assert_eq!(query.provider_bases(), provider_bases);
        assert_eq!(query.has_shared_plan(), shared_plan);
        assert!(query.has_sibling_keys());
    }
}

fn plan_job(support: PlanSupport) -> Job {
    let mut card = Quota {
        provider: "plans".to_owned(),
        name: "plans".to_owned(),
        kind: QuotaKind::Plan,
        ..Quota::default()
    };
    card.member = "plans".to_owned();
    Job {
        query: PlanQuery::new(Vec::new(), "key"),
        card,
        support,
    }
}

#[test]
fn p16_several_plans_are_display_only_and_keep_their_terms() {
    let dir = tempfile::tempdir().expect("dir");
    let quotas = QuotaStore::new(dir.path());
    let until = UNIX_EPOCH + Duration::from_secs(4_102_444_800);
    record(
        &quotas,
        plan_job(PlanSupport::Certain),
        Ok(vec![
            PlanCard::new("solo")
                .with_windows(vec![PlanWindow::new("Day", 10.0)])
                .with_term(until, "auto"),
        ]),
    );
    let cards = quotas.report(&["plans".to_owned()]);
    assert_eq!(cards.len(), 1);
    assert!(!cards[0].display_only);
    assert_eq!(
        cards[0].until,
        Some(hofund_router::quota::quota_time(until))
    );
    assert_eq!(cards[0].renew, "auto");

    let dir = tempfile::tempdir().expect("dir");
    let quotas = QuotaStore::new(dir.path());
    record(
        &quotas,
        plan_job(PlanSupport::Certain),
        Ok(vec![
            PlanCard::new("team-a")
                .with_user("team a")
                .with_windows(vec![PlanWindow::new("Day", 10.0)])
                .with_term(until, "off"),
            PlanCard::new("team-b")
                .with_user("team b")
                .with_windows(vec![PlanWindow::new("Day", 20.0)]),
        ]),
    );
    let cards = quotas.report(&["plans".to_owned()]);
    assert_eq!(cards.len(), 2);
    assert!(cards.iter().all(|card| card.display_only));
    let first = cards
        .iter()
        .find(|card| card.plan == "team-a")
        .expect("team-a");
    assert_eq!(first.until, Some(hofund_router::quota::quota_time(until)));
    let second = cards
        .iter()
        .find(|card| card.plan == "team-b")
        .expect("team-b");
    assert_eq!(second.until, None);
}

#[test]
fn d271_plan_window_exclusions_reach_routing_and_caps() {
    let dir = tempfile::tempdir().expect("dir");
    let quotas = QuotaStore::new(dir.path());
    let now = UNIX_EPOCH + Duration::from_secs(1_900_000_000);
    record(
        &quotas,
        plan_job(PlanSupport::Certain),
        Ok(vec![PlanCard::new("plan").with_windows(vec![
            PlanWindow::new("5 hours", 100.0)
                .with_span(Duration::from_secs(5 * 3600))
                .with_excluded_models(vec!["free-model".to_owned()]),
        ])]),
    );
    let allowances = quotas.allowances(now);
    let allowance = &allowances[0];
    assert!(!allowance.available("paid-model", now));
    assert!(allowance.available("free-model", now));
    assert!(allowance.available("FREE-model", now));
    assert_eq!(allowance.used_for_routing("paid-model", now), 100.0);
    assert_eq!(allowance.used_for_routing("free-model", now), 0.0);
    assert_eq!(allowance.cap_used("paid-model", now), 100.0);
    assert_eq!(allowance.cap_used("free-model", now), 0.0);
    assert!(allowance.renewals("free-model", now).is_empty());
    assert_eq!(
        quotas.report(&["plans".to_owned()])[0].windows[0].used,
        100.0
    );
}

#[test]
fn p17_a_possible_plan_shows_a_failed_read_only_after_a_proven_one() {
    let dir = tempfile::tempdir().expect("dir");
    let quotas = QuotaStore::new(dir.path());
    record(
        &quotas,
        plan_job(PlanSupport::Possible),
        Err(PluginError::status_error(401, "no plan")),
    );
    assert!(quotas.report(&["plans".to_owned()]).is_empty());

    record(
        &quotas,
        plan_job(PlanSupport::Certain),
        Err(PluginError::status_error(401, "no plan")),
    );
    let cards = quotas.report(&["plans".to_owned()]);
    assert_eq!(cards.len(), 1);
    assert!(!cards[0].error.is_empty());
}

#[test]
fn d308_plan_run_out_reaches_the_card_and_routing_allowance() {
    let dir = tempfile::tempdir().expect("dir");
    let quotas = QuotaStore::new(dir.path());
    let now = UNIX_EPOCH + Duration::from_secs(1_900_000_000);
    let runs_out_at = now + Duration::from_secs(3600);
    record(
        &quotas,
        plan_job(PlanSupport::Certain),
        Ok(vec![PlanCard::new("plan").with_windows(vec![
            PlanWindow::new("Credits", 25.0)
                .with_count(250.0, 1000.0, "credits")
                .with_runs_out(Some(runs_out_at), Some(300.0)),
        ])]),
    );
    let cards = quotas.report(&["plans".to_owned()]);
    assert_eq!(
        cards[0].windows[0].runs_out_at,
        Some(hofund_router::quota::quota_time(runs_out_at))
    );
    assert_eq!(cards[0].windows[0].runs_out, 300.0);
    let allowances = quotas.allowances(now);
    assert_eq!(allowances[0].windows[0].runs_out_at, Some(runs_out_at));
    assert_eq!(allowances[0].windows[0].runs_out, 300.0);
}
