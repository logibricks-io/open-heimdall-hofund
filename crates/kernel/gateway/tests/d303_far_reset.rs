//! Final far-quota responses end client turns without live upstreams.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use hofund_codec::{AnthropicMessages, Codec, GenerativeLanguage, OpenAiChat, OpenAiResponses};
use hofund_gateway::{GENERATIVE_STREAM, GENERATIVE_UNARY, Gateway};
use hofund_ir::Request as ModelRequest;
use hofund_plugin_api::{MemberId, MemberKey, PluginError, PresetId, responses_ws as wire};
use hofund_router::{Completion, FailoverPolicy, Hop, Member, Router, Snapshot};
use hofund_usage::Ledger;
use tower::ServiceExt;

const MESSAGE: &str = "usage cap reached: every account is held - weekly window at 100%.";

struct Fails {
    id: MemberId,
    hits: Arc<AtomicUsize>,
    status: u16,
    retry_after: Option<Duration>,
}

#[async_trait]
impl Member for Fails {
    fn id(&self) -> &MemberId {
        &self.id
    }

    fn route_id(&self) -> &str {
        "primary"
    }

    fn protocol(&self) -> &str {
        "plain"
    }

    async fn execute(
        &self,
        _request: ModelRequest,
        _inbound_protocol: &str,
    ) -> Result<Completion, PluginError> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        let error = PluginError::quota_status(self.status, MESSAGE);
        Err(match self.retry_after {
            Some(after) => error.with_retry_after(after),
            None => error,
        })
    }
}

fn app(status: u16, retry_after: Option<Duration>) -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("temp dir");
    let usage = Arc::new(Ledger::open(&dir.path().join("usage.sqlite")).expect("usage"));
    let member = Arc::new(Fails {
        id: MemberId::from_preset(
            PresetId::try_from("primary").expect("preset"),
            MemberKey::from_static("row"),
        ),
        hits: Arc::new(AtomicUsize::new(0)),
        status,
        retry_after,
    });
    let routes = BTreeMap::from([(
        "demo".to_owned(),
        vec![Hop {
            member,
            wire_model: None,
            max_output_tokens: None,
            catalog_output_tokens: None,
            context_window: None,
            patience: None,
            weight: 1,
            free: false,
            cold_after: hofund_router::affinity::CACHE_COLD,
            nearly_spent: false,
            fallback: false,
            effort: String::new(),
            service_tier: String::new(),
            units: Vec::new(),
        }],
    )]);
    let codecs = HashMap::from([
        (
            "/v1/chat/completions".to_owned(),
            Arc::new(OpenAiChat) as Arc<dyn Codec>,
        ),
        ("/v1/responses".to_owned(), Arc::new(OpenAiResponses)),
        ("/v1/messages".to_owned(), Arc::new(AnthropicMessages)),
        (GENERATIVE_UNARY.to_owned(), Arc::new(GenerativeLanguage)),
        (GENERATIVE_STREAM.to_owned(), Arc::new(GenerativeLanguage)),
    ]);
    let app = Gateway::new(
        Snapshot::new(Router::from_hops(routes, FailoverPolicy::default())),
        "secret".to_owned(),
        codecs,
        usage,
    )
    .into_router();
    (app, dir)
}

async fn post(app: axum::Router, path: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let body = if path.starts_with("/v1beta/") {
        r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#
    } else if path == "/v1/messages" {
        r#"{"model":"demo","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#
    } else if path == "/v1/responses" {
        r#"{"model":"demo","input":"hi"}"#
    } else {
        r#"{"model":"demo","messages":[{"role":"user","content":"hi"}]}"#
    };
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("authorization", "Bearer secret")
                .body(Body::from(body))
                .expect("request"),
        )
        .await
        .expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body")
        .to_vec();
    (status, headers, body)
}

use axum::http::HeaderMap;

#[derive(Clone, Copy)]
enum Expected {
    Responses,
    Chat,
    Messages,
    Generative,
}

fn cases() -> [(&'static str, &'static dyn Codec, Expected); 4] {
    [
        ("/v1/chat/completions", &OpenAiChat, Expected::Chat),
        ("/v1/responses", &OpenAiResponses, Expected::Responses),
        ("/v1/messages", &AnthropicMessages, Expected::Messages),
        (
            "/v1beta/models/demo:generateContent",
            &GenerativeLanguage,
            Expected::Generative,
        ),
    ]
}

#[tokio::test]
async fn d303_far_quota_ends_the_turn_in_every_protocol() {
    const AFTER: u64 = 10_800;
    for (path, _codec, expected) in cases() {
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_secs() as i64;
        let (app, _dir) = app(429, Some(Duration::from_secs(AFTER)));
        let (status, headers, bytes) = post(app, path).await;
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_secs() as i64;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{path}");
        assert_eq!(
            headers
                .get("x-should-retry")
                .and_then(|value| value.to_str().ok()),
            Some("false"),
            "{path}"
        );
        assert_eq!(
            headers
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Some("10800"),
            "{path}"
        );
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(body["error"]["message"], MESSAGE, "{path}");
        match expected {
            Expected::Responses => {
                assert_eq!(body["error"]["type"], "usage_limit_reached");
                assert_eq!(body["error"]["code"], "insufficient_quota");
                assert_eq!(body["error"]["resets_in_seconds"], AFTER);
                let resets_at = body["error"]["resets_at"].as_i64().expect("reset");
                assert!(resets_at >= before + AFTER as i64, "{path}");
                assert!(resets_at <= after + AFTER as i64, "{path}");
                let promo = headers
                    .get(wire::PROMO_MESSAGE_HEADER)
                    .and_then(|value| value.to_str().ok())
                    .expect("promo");
                assert!(promo.contains("usage cap reached"));
                assert!(!promo.ends_with('.'));
            }
            Expected::Chat => {
                assert_eq!(body["error"]["type"], "rate_limit_error");
                assert_eq!(body["error"]["code"], "insufficient_quota");
            }
            Expected::Messages => {
                assert_eq!(body["error"]["type"], "rate_limit_error");
                assert!(body["error"].get("code").is_none());
            }
            Expected::Generative => {
                assert_eq!(body["error"]["status"], "RESOURCE_EXHAUSTED");
                let details = body["error"]["details"].as_array().expect("details");
                assert!(details.iter().any(|detail| {
                    detail["@type"]
                        .as_str()
                        .is_some_and(|kind| kind.ends_with(".RetryInfo"))
                        && detail["retryDelay"] == "10800s"
                }));
            }
        }
    }
}

#[tokio::test]
async fn d303_near_missing_and_non_429_waits_stay_unchanged() {
    for (path, codec, _expected) in cases() {
        for (status, after) in [(429, None), (429, Some(300)), (503, Some(10_800))] {
            let (app, _dir) = app(status, after.map(Duration::from_secs));
            let (actual_status, headers, body) = post(app, path).await;
            assert_eq!(actual_status.as_u16(), status, "{path}");
            assert_eq!(body, codec.encode_error(status, MESSAGE), "{path}");
            assert!(headers.get("x-should-retry").is_none(), "{path}");
            assert!(headers.get(wire::PROMO_MESSAGE_HEADER).is_none(), "{path}");
        }
    }
}
