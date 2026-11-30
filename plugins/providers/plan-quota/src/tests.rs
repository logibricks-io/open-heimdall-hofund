use std::time::{Duration, UNIX_EPOCH};

use hofund_kit_upstream::wiremock::matchers::{header, header_exists, method, path, query_param};
use hofund_kit_upstream::wiremock::{Mock, MockServer, ResponseTemplate};
use hofund_plugin_api::{HostContext, PlanQuery, PluginId};
use hofund_plugin_sdk::json::{Value, json};

use crate::control_plans::{tc3_signature, volc_signature};
use crate::{Reader, Source, read_source};

fn host() -> (tempfile::TempDir, HostContext) {
    let root = tempfile::tempdir().expect("tempdir");
    let host = hofund_kit_upstream::runtime_host(
        PluginId::from_static("plan-quota"),
        "test-key",
        root.path(),
        hofund_kit_upstream::HttpLimits::new(Duration::from_secs(1), Duration::from_secs(2)),
    )
    .expect("host");
    (root, host)
}

fn query() -> PlanQuery {
    PlanQuery::new(Vec::new(), "test-key")
        .with_access_key("test-access-id", "test-access-secret")
        .with_now(UNIX_EPOCH + Duration::from_secs(1_793_548_815))
}

fn b64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let value = chunk
            .iter()
            .enumerate()
            .fold(0_u32, |value, (index, byte)| {
                value | (u32::from(*byte) << (16 - index * 8))
            });
        for index in 0..4 {
            if index > chunk.len() {
                break;
            }
            let shift = 18 - index * 6;
            out.push(char::from(ALPHABET[((value >> shift) & 63) as usize]));
        }
    }
    out
}

fn jwt(claims: Value) -> String {
    format!("e30.{}.signature", b64url(claims.to_string().as_bytes()))
}

#[test]
fn p1_kimi_reads_counted_and_every_month_share_form() {
    hofund_kit_upstream::block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/usages"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "usage": {"limit": "100", "used": "30", "resetTime": "2026-10-31T05:24:18.44Z"},
                "limits": [
                    {"window": {"duration": 300, "timeUnit": "TIME_UNIT_MINUTE"}, "detail": {"limit": "100", "remaining": "88", "resetTime": "2026-10-29T09:00:00Z"}},
                    {"window": {"duration": 1, "timeUnit": "TIME_UNIT_WEEK"}, "detail": {"limit": 100, "used": 20}}
                ],
                "usages": {
                    "limitMonthTotal": {"usedRatio": "0.4", "resetTime": 1_794_873_600_000_i64},
                    "limit_month_code": {"used_ratio": 0.1},
                    "limit_7d": {"used_ratio": 0.3012, "reset_time": "2026-10-31T05:24:18Z"},
                    "limit_5h": {"used_ratio": 0.1234}
                }
            })))
            .mount(&server)
            .await;
        let (_root, host) = host();
        let cards =
            crate::key_plans::read_kimi(&query(), &host, &format!("{}/usages", server.uri()))
                .await
                .expect("Kimi plan");
        let windows = cards[0].windows();
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].name(), "5 hours");
        assert!((windows[0].used() - 12.34).abs() < 1e-9);
        assert_eq!(windows[1].name(), "7 days");
        assert!((windows[1].used() - 30.12).abs() < 1e-9);
        assert_eq!(windows[2].name(), "Month");
        assert_eq!(windows[2].span(), Some(Duration::from_secs(30 * 86_400)));
        assert_eq!(
            windows[2].resets_at(),
            Some(UNIX_EPOCH + Duration::from_secs(1_794_873_600))
        );

        let month_code_only = json!({"usages": {
            "limit_5h": {"used_ratio": 0.25},
            "limit_month_code": {"used_ratio": 0.5, "reset_time": "2026-11-17T00:00:00Z"}
        }});
        let parsed = crate::key_plans::parse_kimi(month_code_only.to_string().as_bytes())
            .expect("code share");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].name(), "Month");
        assert_eq!(parsed[1].used(), 50.0);
        let counted = crate::key_plans::parse_kimi(br#"{"limits":[{"window":{"duration":1,"timeUnit":"TIME_UNIT_MONTH"},"detail":{"limit":100,"remaining":50,"resetTime":1794873600}}]}"#)
            .expect("counted month");
        assert_eq!(counted[0].name(), "Month");
        assert_eq!(counted[0].used(), 50.0);
    });
}

#[test]
fn p2_zhipu_reads_windows_team_fallback_and_plan_term() {
    hofund_kit_upstream::block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/monitor/usage/quota/limit"))
            .and(header("authorization", "test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 200, "success": true,
                "data": {"level": "pro", "limits": [
                    {"type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 12, "nextResetTime": 1_790_000_000_000_i64},
                    {"type": "TOKENS_LIMIT", "unit": 6, "number": 7, "percentage": 40, "nextResetTime": 1_790_500_000_000_i64},
                    {"type": "TIME_LIMIT", "unit": 5, "number": 1, "percentage": 3}
                ]}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/biz/subscription/list"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 200, "success": true,
                "data": [{"productName": "GLM Coding Pro", "status": "VALID", "autoRenew": 1, "nextRenewTime": "2026-10-18 10:00:00"}]
            })))
            .mount(&server)
            .await;
        let (_root, host) = host();
        let cards = crate::key_plans::read_zhipu(
            &query(),
            &host,
            &format!("{}/api/monitor/usage/quota/limit", server.uri()),
            &server.uri(),
        )
        .await
        .expect("Zhipu plan");
        let card = &cards[0];
        assert_eq!(card.plan(), "pro");
        assert_eq!(card.windows().len(), 3);
        assert_eq!(card.windows()[0].name(), "5 hours");
        assert_eq!(card.windows()[1].name(), "7 days");
        assert!(!card.windows()[2].blocking());
        assert_eq!(card.renew(), "auto");
        assert_eq!(
            card.until(),
            hofund_plugin_sdk::time::parse_rfc3339("2026-10-18T10:00:00+08:00")
        );
        let off = crate::key_plans::parse_zhipu_term(br#"{"data":[{"status":"VALID","valid":"2026-09-18 10:00:00-2026-12-18 10:00:00","autoRenew":false}]}"#)
            .expect("off term");
        assert_eq!(off.1, "off");
        assert_eq!(
            off.0,
            hofund_plugin_sdk::time::parse_rfc3339("2026-12-18T10:00:00+08:00").expect("date")
        );

        let team_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/monitor/usage/quota/limit"))
            .and(query_param("type", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 200, "success": true,
                "data": {"level": "team", "limits": [
                    {"type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 55}
                ]}
            })))
            .mount(&team_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/monitor/usage/quota/limit"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 200, "success": true, "data": {"level": "", "limits": []}
            })))
            .mount(&team_server)
            .await;
        let fallback = crate::key_plans::read_zhipu(
            &query(),
            &host,
            &format!("{}/api/monitor/usage/quota/limit", team_server.uri()),
            &team_server.uri(),
        )
        .await
        .expect("Zhipu team plan");
        assert_eq!(fallback[0].plan(), "GLM Coding Team");
        assert_eq!(fallback[0].windows().len(), 1);
        assert_eq!(fallback[0].windows()[0].used(), 55.0);

        let team = crate::key_plans::parse_zhipu(br#"{"success":true,"data":{"level":"team","limits":[{"type":"CREDIT_LIMIT","unit":3,"number":0,"percentage":42}]}}"#)
            .expect("team window");
        assert_eq!(team.1[0].name(), "5 hours");
        let rate_limited =
            crate::key_plans::parse_zhipu(br#"{"code":1302,"msg":"too busy","success":false}"#)
                .expect_err("envelope rate limit");
        assert_eq!(rate_limited.status(), Some(429));
        let refused =
            crate::key_plans::parse_zhipu(br#"{"code":1000,"msg":"bad key","success":false}"#)
                .expect_err("refused key");
        assert_eq!(refused.kind(), hofund_plugin_api::PluginErrorKind::Auth);
    });
}

#[test]
fn p3_open_code_reads_all_windows_and_says_why_a_read_failed() {
    hofund_kit_upstream::block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/usage"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"usage": {
                "rolling": {"status": "ok", "percent": 0, "resetsAt": "2026-09-25T20:00:00Z"},
                "weekly": {"status": "ok", "percent": 62, "resetsAt": "2026-09-28T00:00:00Z"},
                "monthly": {"status": "rate-limited", "percent": 100, "resetsAt": "2026-10-11T00:00:00Z"}
            }})))
            .mount(&server)
            .await;
        let (_root, host) = host();
        let cards =
            crate::key_plans::read_open_code(&query(), &host, &format!("{}/usage", server.uri()))
                .await
                .expect("OpenCode plan");
        let windows = cards[0].windows();
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].resets_at(), None);
        assert_eq!(windows[1].used(), 62.0);
        assert_eq!(windows[2].name(), "Month");

        let denied = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/usage"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_json(json!({"error": {"message": "subscription required"}})),
            )
            .mount(&denied)
            .await;
        let error =
            crate::key_plans::read_open_code(&query(), &host, &format!("{}/usage", denied.uri()))
                .await
                .expect_err("no subscription");
        assert!(
            error.to_string().contains("member who subscribed"),
            "{error}"
        );
        let malformed =
            crate::key_plans::read_open_code(&query(), &host, &format!("{}/usage", server.uri()))
                .await;
        drop(malformed);
        let shape = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/usage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"usage": {"fiveHour": {"used": 3}}, "plan": "go"})),
            )
            .mount(&shape)
            .await;
        let error =
            crate::key_plans::read_open_code(&query(), &host, &format!("{}/usage", shape.uri()))
                .await
                .expect_err("unknown shape");
        assert!(error.to_string().contains("usage.fiveHour"), "{error}");
        assert!(!error.to_string().contains('3'), "{error}");
    });
}

#[test]
fn d271_open_code_windows_exclude_only_explicit_free_models() {
    hofund_kit_upstream::block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"usage": {
                "rolling": {"status": "rate-limited", "percent": 100, "resetsAt": "2026-09-25T20:00:00Z"},
                "weekly": {"status": "rate-limited", "percent": 100, "resetsAt": "2026-09-28T00:00:00Z"}
            }})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
                {"id": "paid-model", "go": {"monthly_usage": {"go": 200}}},
                {"id": "free-model", "go": {"monthly_usage": null}},
                {"id": "missing", "go": {}},
                {"id": "number", "go": {"monthly_usage": 0}},
                {"id": "object", "go": {"monthly_usage": {}}},
                {"id": "string", "go": "free"},
                {"id": "legacy-zero", "cost": {"text": {
                    "input": {"price": 0, "cache": {"read": 0, "write": 0}},
                    "output": {"price": 0}
                }}}
            ]})))
            .expect(1)
            .mount(&server)
            .await;
        let (_root, host) = host();
        let cards =
            crate::key_plans::read_open_code(&query(), &host, &format!("{}/usage", server.uri()))
                .await
                .expect("plan");
        for window in cards[0].windows() {
            assert_eq!(
                window.excluded_models(),
                ["free-model".to_owned(), "legacy-zero".to_owned()],
            );
        }
    });
}

#[test]
fn p4_command_code_adds_month_credits_and_keeps_the_cached_plan() {
    hofund_kit_upstream::block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/alpha/billing/credits"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "credits": {"monthlyCredits": 5.2207933742, "purchasedCredits": 0, "freeCredits": 0},
                "windowLimits": {"limited": true,
                    "fiveHour": {"used": 0.0866816244, "cap": 14, "resetAt": 4_102_444_800_000_i64},
                    "weekly": {"used": 0.8971969678, "cap": 35, "resetAt": 4_102_444_800_000_i64}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/alpha/billing/subscriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "success": true,
                "data": {"planId": "individual-go-monthly", "status": "active", "currentPeriodEnd": 4_102_444_800_000_i64, "cancelAtPeriodEnd": false}
            })))
            .mount(&server)
            .await;
        let (_root, host) = host();
        let reader = Reader::default();
        let source = Source::CommandCode {
            credits: format!("{}/alpha/billing/credits", server.uri()),
            subscriptions: format!("{}/alpha/billing/subscriptions", server.uri()),
        };
        let cards = read_source(&reader, &query(), &host, source.clone())
            .await
            .expect("Command Code");
        let card = &cards[0];
        assert_eq!(card.plan(), "Go");
        assert_eq!(card.windows().len(), 3);
        assert_eq!(card.windows()[0].name(), "5 hours");
        assert_eq!(card.windows()[1].name(), "Weekly");
        assert_eq!(card.windows()[2].display(), "$4.78 / $10.00");
        assert_eq!(card.renew(), "auto");

        Mock::given(method("GET"))
            .and(path("/alpha/billing/subscriptions"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let later = query().with_now(query().now() + Duration::from_secs(601));
        let cards = read_source(&reader, &later, &host, source)
            .await
            .expect("cached plan");
        assert_eq!(cards[0].plan(), "Go");
        assert_eq!(cards[0].windows().len(), 3);
    });
}

#[test]
fn p5_mini_max_reads_general_aside_counts_and_used_up_windows() {
    hofund_kit_upstream::block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/token_plan/remains"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "model_remains": [
                    {"model_name": "general", "start_time": 1_791_040_000_000_i64, "end_time": 1_791_126_400_000_i64,
                        "current_interval_total_count": 0, "current_interval_usage_count": 0, "current_interval_remaining_percent": 94, "current_interval_status": 1,
                        "weekly_start_time": 1_791_043_200_000_i64, "weekly_end_time": 1_791_648_000_000_i64,
                        "current_weekly_total_count": 0, "current_weekly_remaining_percent": 93, "current_weekly_status": 1},
                    {"model_name": "video", "start_time": 1_791_043_200_000_i64, "end_time": 1_791_129_600_000_i64,
                        "current_interval_total_count": 5, "current_interval_usage_count": 1, "current_interval_remaining_percent": 80, "current_interval_status": 1,
                        "weekly_start_time": 1_791_043_200_000_i64, "weekly_end_time": 1_791_648_000_000_i64,
                        "current_weekly_total_count": 35, "current_weekly_usage_count": 0, "current_weekly_remaining_percent": 0, "current_weekly_status": 2},
                    {"model_name": "music", "current_interval_status": 3, "current_interval_total_count": 0, "current_weekly_status": 3, "current_weekly_total_count": 0}
                ],
                "base_resp": {"status_code": 0, "status_msg": "success"}
            })))
            .mount(&server)
            .await;
        let (_root, host) = host();
        let cards = crate::key_plans::read_mini_max(
            &query(),
            &host,
            &format!("{}/v1/token_plan/remains", server.uri()),
        )
        .await
        .expect("MiniMax plan");
        let windows = cards[0].windows();
        assert_eq!(windows.len(), 4);
        assert_eq!(windows[0].name(), "24 hours");
        assert_eq!(windows[0].used(), 6.0);
        assert_eq!(windows[1].name(), "7 days");
        assert_eq!(windows[2].name(), "Video · 24 hours");
        assert_eq!(windows[2].amount(), 1.0);
        assert_eq!(windows[2].limit(), 5.0);
        assert_eq!(windows[2].unit(), "videos");
        assert!(!windows[2].blocking());
        assert_eq!(windows[3].used(), 100.0);
        assert_eq!(windows[3].amount(), 35.0);

        let mismatch = crate::key_plans::parse_mini_max(br#"{"model_remains":[{"model_name":"video","current_interval_total_count":5,"current_interval_usage_count":2,"current_interval_remaining_percent":50,"current_interval_status":1}],"base_resp":{"status_code":0}}"#)
            .expect("count mismatch");
        assert_eq!(mismatch[0].limit(), 0.0);
    });
}

#[test]
fn p6_ollama_reads_included_allowance_and_credit_fallback() {
    hofund_kit_upstream::block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/balance"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "included": {"balance_usd": 72.5, "allowance_usd": 100, "period": {"from": "2026-09-15T09:30:00Z", "until": "2026-10-15T09:30:00Z"}},
                "purchased": {"balance_usd": 25.0}
            })))
            .mount(&server)
            .await;
        let (_root, host) = host();
        let cards = crate::key_plans::read_ollama(
            &query(),
            &host,
            &format!("{}/api/balance", server.uri()),
        )
        .await
        .expect("Ollama plan");
        let window = &cards[0].windows()[0];
        assert_eq!(window.name(), "Month");
        assert_eq!(window.amount(), 27.5);
        assert_eq!(window.limit(), 100.0);
        assert_eq!(window.unit(), "USD");
        assert!(!window.blocking());
        assert_eq!(window.span(), Some(Duration::from_secs(30 * 86_400)));
    });
}

#[test]
fn p7_step_fun_reads_windows_term_and_renews_an_expiring_session() {
    hofund_kit_upstream::block_on(async {
        let server = MockServer::start().await;
        let account = "4161";
        let access =
            jwt(json!({"activated": true, "oasis_id": account, "exp": 1_793_548_815 + 120}));
        let refresh = jwt(
            json!({"device_id": "web-1", "oasis_id": account, "exp": 1_793_548_815 + 2_592_000}),
        );
        let renewed =
            jwt(json!({"activated": true, "oasis_id": account, "exp": 1_793_548_815 + 3600}));
        let session = format!("{access}...{refresh}");
        Mock::given(method("POST"))
            .and(path(
                "/passport/proto.api.passport.v1.PassportService/RefreshToken",
            ))
            .and(header("oasis-appid", "20700"))
            .and(header("oasis-webid", "web-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"accessToken": {"raw": renewed}, "refreshToken": {"raw": refresh}}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/step.openapi.devcenter.Dashboard/QueryStepPlanRateLimit"))
            .and(header(
                "cookie",
                format!("Oasis-Token={renewed}...{refresh}").as_str(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "five_hour_usage_left_rate": 0.6, "five_hour_usage_reset_time": "1790680000",
                "weekly_usage_left_rate": "0.9", "weekly_usage_reset_time": "1791200000",
                "plan_credit_rate_limit": {"subscription_credit_left_rate": 0.87, "subscription_credit_reset_time": "1792000000"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/step.openapi.devcenter.Dashboard/GetStepPlanStatus"))
            .and(header(
                "cookie",
                format!("Oasis-Token={renewed}...{refresh}").as_str(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"subscription": {"name": "Plus", "expired_at": "1793000000", "auto_renew": true}})))
            .mount(&server)
            .await;
        let (_root, host) = host();
        let reader = Reader::default();
        let source = Source::StepFun {
            platform: server.uri(),
            app: "20700".to_owned(),
        };
        let query = query().with_session_token(session);
        let cards = read_source(&reader, &query, &host, source)
            .await
            .expect("Step Plan");
        let card = &cards[0];
        assert_eq!(card.plan(), "Plus");
        assert_eq!(card.windows().len(), 3);
        assert_eq!(card.windows()[0].used(), 40.0);
        assert!((card.windows()[1].used() - 10.0).abs() < 1e-9);
        assert_eq!(card.windows()[2].used(), 13.0);
        assert_eq!(card.renew(), "auto");
        assert!(card.until().is_some());
    });
}

fn d308_usage(plan: &str, remaining: &str) -> Value {
    json!({
        "schema_version": 1,
        "observed_at_ms": 1_767_196_800_000_i64,
        "scope": "personal_account",
        "account": {"id": "123456789012345678"},
        "plan": {
            "state": "known",
            "family": "token",
            "name": plan,
            "subscription": {"id": "123456", "expires_at_ms": 1_769_875_200_000_i64}
        },
        "quota": {
            "state": "known",
            "allowed": true,
            "reason": null,
            "windows": [],
            "credit_buckets": [{
                "type": "subscription",
                "total": "1600000000",
                "remaining": remaining,
                "used_percent": 38.5625,
                "resets_at_ms": null,
                "expires_at_ms": 1_769_875_200_000_i64
            }]
        }
    })
}

async fn d308_assert_mixed_payg_skipped(plan_first: bool, with_session: bool) {
    let server = MockServer::start().await;
    if with_session {
        Mock::given(method("POST"))
            .and(path(
                "/api/step.openapi.devcenter.Dashboard/QueryStepPlanRateLimit",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "five_hour_usage_left_rate": 0.6,
                "five_hour_usage_reset_time": "1793548815"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(
                "/api/step.openapi.devcenter.Dashboard/GetStepPlanStatus",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"subscription": {"name": "Session-Plan", "expired_at": "1793000000"}}),
            ))
            .mount(&server)
            .await;
    }
    let plan = vec![
        format!("{}/step_plan/v1", server.uri()),
        format!("{}/step_plan", server.uri()),
    ];
    let payg = vec![format!("{}/v1", server.uri()), server.uri()];
    let mut provider_bases = if plan_first {
        plan.clone()
    } else {
        payg.clone()
    };
    provider_bases.extend(if plan_first { payg.clone() } else { plan });
    let mut query = PlanQuery::new(payg, "key-payg")
        .with_provider_bases(provider_bases)
        .with_sibling_keys(true)
        .with_now(UNIX_EPOCH + Duration::from_secs(1_793_548_815));
    if with_session {
        let access =
            jwt(json!({"activated": true, "oasis_id": "4161", "exp": 1_793_548_815 + 3600}));
        let refresh = jwt(json!({
            "device_id": "web-1", "oasis_id": "4161", "exp": 1_793_548_815 + 2_592_000
        }));
        query = query.with_session_token(format!("{access}...{refresh}"));
    }
    let result = read_source(
        &Reader::default(),
        &query,
        &host().1,
        Source::StepFun {
            platform: server.uri(),
            app: "20700".to_owned(),
        },
    )
    .await;
    let calls = server
        .received_requests()
        .await
        .expect("requests")
        .iter()
        .map(|request| format!("{} {}", request.method, request.url.path()))
        .collect::<Vec<_>>();
    assert!(calls.is_empty(), "pay-as-you-go key made calls: {calls:?}");
    let cards = result.expect("pay-as-you-go key in a mixed provider");
    assert!(cards.is_empty(), "unexpected plan card: {cards:?}");
}

#[test]
fn d308_payg_key_beside_plan_keys_without_session_is_skipped() {
    hofund_kit_upstream::block_on(d308_assert_mixed_payg_skipped(true, false));
}

#[test]
fn d308_payg_key_beside_plan_keys_with_session_is_skipped() {
    hofund_kit_upstream::block_on(d308_assert_mixed_payg_skipped(true, true));
}

#[test]
fn d308_payg_provider_with_plan_key_without_session_is_skipped() {
    hofund_kit_upstream::block_on(d308_assert_mixed_payg_skipped(false, false));
}

#[test]
fn d308_payg_provider_with_plan_key_with_session_is_skipped() {
    hofund_kit_upstream::block_on(d308_assert_mixed_payg_skipped(false, true));
}

#[test]
fn d308_step_plan_overflowing_window_durations_return_spanless_windows() {
    hofund_kit_upstream::block_on(async {
        let server = MockServer::start().await;
        let mut usage = d308_usage("Plan-A", "1440000000");
        usage["quota"]["windows"] = json!([
            {"type": "custom-a", "used_percent": 25, "window_ms": 1e308},
            {"type": "custom-b", "used_percent": 50, "duration_seconds": 1e308}
        ]);
        Mock::given(method("GET"))
            .and(path("/step_plan/v1/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(usage))
            .mount(&server)
            .await;
        let query = PlanQuery::new(vec![format!("{}/step_plan/v1", server.uri())], "key-main");
        let cards = read_source(
            &Reader::default(),
            &query,
            &host().1,
            Source::StepFun {
                platform: server.uri(),
                app: "20700".to_owned(),
            },
        )
        .await
        .expect("overflowing durations leave partial windows");
        assert_eq!(cards[0].windows()[0].span(), None);
        assert_eq!(cards[0].windows()[0].used(), 25.0);
        assert_eq!(cards[0].windows()[1].span(), None);
        assert_eq!(cards[0].windows()[1].used(), 50.0);
    });
}

#[test]
fn d308_step_plan_keys_read_their_own_usage_without_sessions() {
    hofund_kit_upstream::block_on(async {
        let server = MockServer::start().await;
        for (key, plan, remaining) in [
            ("key-main", "Plan-A", "1440000000"),
            ("key-second", "Plan-B", "400000000"),
        ] {
            Mock::given(method("GET"))
                .and(path("/step_plan/v1/usage"))
                .and(header("authorization", format!("Bearer {key}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(d308_usage(plan, remaining)))
                .expect(1)
                .mount(&server)
                .await;
        }
        let (_root, host) = host();
        let reader = Reader::default();
        for (key, plan, used) in [("key-main", "Plan-A", 10.0), ("key-second", "Plan-B", 75.0)] {
            let query = PlanQuery::new(vec![format!("{}/step_plan/v1", server.uri())], key)
                .with_now(UNIX_EPOCH + Duration::from_secs(1_767_196_800));
            let cards = read_source(
                &reader,
                &query,
                &host,
                Source::StepFun {
                    platform: server.uri(),
                    app: "20700".to_owned(),
                },
            )
            .await
            .expect("key-only Step Plan");
            assert_eq!(cards.len(), 1);
            assert_eq!(cards[0].plan(), plan);
            assert_eq!(cards[0].renew(), "");
            assert_eq!(
                cards[0].until(),
                Some(UNIX_EPOCH + Duration::from_secs(1_769_875_200))
            );
            let window = &cards[0].windows()[0];
            assert_eq!(window.name(), "Credits");
            assert_eq!(window.used(), used);
            assert_eq!(window.amount(), 1_600_000_000.0 * used / 100.0);
            assert_eq!(window.limit(), 1_600_000_000.0);
            assert_eq!(window.unit(), "credits");
            assert_eq!(window.resets_at(), None);
        }
    });
}

#[test]
fn d308_step_plan_disallowed_spends_windows_and_no_plan_is_not_a_refusal() {
    hofund_kit_upstream::block_on(async {
        let server = MockServer::start().await;
        let mut disallowed = d308_usage("Plan-A", "1440000000");
        disallowed["quota"]["allowed"] = Value::Bool(false);
        disallowed["quota"]["windows"] = json!([{
            "type": "five_hour",
            "used_percent": 40,
            "resets_at_ms": 1_767_200_000_000_i64
        }]);
        Mock::given(method("GET"))
            .and(path("/step_plan/v1/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(disallowed))
            .mount(&server)
            .await;
        let (_root, host) = host();
        let reader = Reader::default();
        let query = PlanQuery::new(vec![format!("{}/step_plan/v1", server.uri())], "key-main");
        let source = Source::StepFun {
            platform: server.uri(),
            app: "20700".to_owned(),
        };
        let cards = read_source(&reader, &query, &host, source.clone())
            .await
            .expect("disallowed plan");
        assert_eq!(cards[0].windows().len(), 2);
        assert_eq!(cards[0].windows()[0].name(), "5 hours");
        assert_eq!(
            cards[0].windows()[0].span(),
            Some(Duration::from_secs(5 * 3600))
        );
        assert!(
            cards[0]
                .windows()
                .iter()
                .all(|window| window.used() == 100.0)
        );

        let empty_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/step_plan/v1/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "plan": {"family": "none", "name": null, "subscription": null},
                "quota": {
                    "allowed": false,
                    "credit_buckets": [],
                    "reason": "no_active_subscription",
                    "windows": []
                }
            })))
            .mount(&empty_server)
            .await;
        let query = PlanQuery::new(
            vec![format!("{}/step_plan/v1", empty_server.uri())],
            "key-without-plan",
        );
        let source = Source::StepFun {
            platform: empty_server.uri(),
            app: "20700".to_owned(),
        };
        let cards = read_source(&reader, &query, &host, source.clone())
            .await
            .expect("no active plan is a reading, not a refused key");
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].error(), "this StepFun account has no Step Plan");
        assert!(cards[0].windows().is_empty());
        let cards = read_source(&reader, &query.with_sibling_keys(true), &host, source)
            .await
            .expect("one key of several with no plan");
        assert!(cards.is_empty());
    });
}

#[test]
fn d308_step_plan_combines_refill_credits_and_tracks_their_expiry() {
    hofund_kit_upstream::block_on(async {
        let server = MockServer::start().await;
        let mut usage = d308_usage("Plan-A", "983000000");
        usage["quota"]["credit_buckets"][0]["resets_at_ms"] = Value::from(1_769_875_200_000_i64);
        usage["quota"]["credit_buckets"]
            .as_array_mut()
            .expect("buckets")
            .push(json!({
                "type": "booster",
                "total": "400000000",
                "remaining": "400000000",
                "used_percent": 0,
                "resets_at_ms": null,
                "expires_at_ms": 1_768_000_000_000_i64
            }));
        Mock::given(method("GET"))
            .and(path("/step_plan/v1/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(usage))
            .mount(&server)
            .await;
        let (_root, host) = host();
        let query = PlanQuery::new(vec![format!("{}/step_plan/v1", server.uri())], "key-main");
        let cards = read_source(
            &Reader::default(),
            &query,
            &host,
            Source::StepFun {
                platform: server.uri(),
                app: "20700".to_owned(),
            },
        )
        .await
        .expect("plan with refill credits");
        let window = &cards[0].windows()[0];
        assert_eq!(window.amount(), 617_000_000.0);
        assert_eq!(window.limit(), 2_000_000_000.0);
        assert_eq!(
            window.resets_at(),
            Some(UNIX_EPOCH + Duration::from_secs(1_769_875_200))
        );
        assert_eq!(
            window.runs_out_at(),
            Some(UNIX_EPOCH + Duration::from_secs(1_768_000_000))
        );
        assert_eq!(window.runs_out(), Some(400_000_000.0));
    });
}

#[test]
fn d308_step_plan_key_refusal_and_missing_query_explain_the_remedy() {
    hofund_kit_upstream::block_on(async {
        let (_root, host) = host();
        for (status, body, expected) in [
            (
                401,
                json!({"error": {"message": "Incorrect API key provided", "type": "invalid_api_key"}}),
                "paste a current one",
            ),
            (404, json!({"error": {"message": "not found"}}), "sign in"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/step_plan/v1/usage"))
                .respond_with(ResponseTemplate::new(status).set_body_json(body))
                .mount(&server)
                .await;
            let query = PlanQuery::new(
                vec![format!("{}/step_plan/v1", server.uri())],
                "refused-key",
            );
            let error = read_source(
                &Reader::default(),
                &query,
                &host,
                Source::StepFun {
                    platform: server.uri(),
                    app: "20700".to_owned(),
                },
            )
            .await
            .expect_err("unreadable key");
            assert!(error.to_string().contains(expected), "{error}");
            if status == 401 {
                assert!(error.to_string().contains("Incorrect API key provided"));
                assert_eq!(error.kind(), hofund_plugin_api::PluginErrorKind::Auth);
            } else {
                assert_eq!(error.status(), Some(status));
            }
        }
    });
}

#[test]
fn d308_step_plan_session_fallback_never_crosses_key_accounts() {
    hofund_kit_upstream::block_on(async {
        let server = MockServer::start().await;
        let mode = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let responding = std::sync::Arc::clone(&mode);
        Mock::given(method("GET"))
            .and(path("/step_plan/v1/usage"))
            .respond_with(move |_: &hofund_kit_upstream::wiremock::Request| {
                match responding.load(std::sync::atomic::Ordering::SeqCst) {
                    0 => ResponseTemplate::new(404)
                        .set_body_json(json!({"error": {"message": "not found"}})),
                    1 => {
                        let mut usage = d308_usage("Plan-A", "1440000000");
                        usage["quota"]["windows"] = json!([{"kind": "rpm", "limit": 30}]);
                        ResponseTemplate::new(200).set_body_json(usage)
                    }
                    _ => {
                        ResponseTemplate::new(200).set_body_json(d308_usage("Plan-A", "1440000000"))
                    }
                }
            })
            .mount(&server)
            .await;
        let account = "4161";
        let access =
            jwt(json!({"activated": true, "oasis_id": account, "exp": 1_793_548_815 + 3600}));
        let refresh = jwt(
            json!({"device_id": "web-1", "oasis_id": account, "exp": 1_793_548_815 + 2_592_000}),
        );
        let session = format!("{access}...{refresh}");
        Mock::given(method("POST"))
            .and(path(
                "/api/step.openapi.devcenter.Dashboard/QueryStepPlanRateLimit",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "five_hour_usage_left_rate": 0.6,
                "five_hour_usage_reset_time": "1793548815"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(
                "/api/step.openapi.devcenter.Dashboard/GetStepPlanStatus",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"subscription": {"name": "Session-Plan", "expired_at": "1793000000"}}),
            ))
            .mount(&server)
            .await;
        let (_root, host) = host();
        let reader = Reader::default();
        let query = PlanQuery::new(vec![format!("{}/step_plan/v1", server.uri())], "key-main")
            .with_now(UNIX_EPOCH + Duration::from_secs(1_793_548_815))
            .with_session_token(session);
        let source = Source::StepFun {
            platform: server.uri(),
            app: "20700".to_owned(),
        };
        for expected in ["Session-Plan", "Session-Plan"] {
            let cards = read_source(&reader, &query, &host, source.clone())
                .await
                .expect("session fallback");
            assert_eq!(cards[0].plan(), expected);
            mode.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let cards = read_source(&reader, &query, &host, source.clone())
            .await
            .expect("complete key reading");
        assert_eq!(cards[0].plan(), "Plan-A");
        assert_eq!(cards[0].windows().len(), 1);

        mode.store(0, std::sync::atomic::Ordering::SeqCst);
        let cards = read_source(
            &reader,
            &query.clone().with_sibling_keys(true),
            &host,
            source.clone(),
        )
        .await
        .expect("the only key on this plan may use its saved session");
        assert_eq!(cards[0].plan(), "Session-Plan");
        let error = read_source(
            &reader,
            &query.clone().with_sibling_keys(true).with_shared_plan(true),
            &host,
            source.clone(),
        )
        .await
        .expect_err("another key on the same plan cannot use the session account");
        assert_eq!(error.status(), Some(404));
        assert_eq!(
            error.to_string(),
            "StepFun didn't tell this key its Step Plan"
        );

        mode.store(2, std::sync::atomic::Ordering::SeqCst);
        let before = server
            .received_requests()
            .await
            .expect("requests")
            .iter()
            .filter(|request| request.url.path() == "/step_plan/v1/usage")
            .count();
        let payg_bases = vec![format!("{}/v1", server.uri())];
        let payg = PlanQuery::new(payg_bases.clone(), "key-main")
            .with_provider_bases(payg_bases)
            .with_now(query.now())
            .with_session_token(query.session_token());
        let cards = read_source(&reader, &payg, &host, source)
            .await
            .expect("pay-as-you-go session reading");
        assert_eq!(cards[0].plan(), "Session-Plan");
        let after = server
            .received_requests()
            .await
            .expect("requests")
            .iter()
            .filter(|request| request.url.path() == "/step_plan/v1/usage")
            .count();
        assert_eq!(after, before);
    });
}

#[test]
fn p8_volcengine_signs_and_reads_coding_and_agent_windows() {
    hofund_kit_upstream::block_on(async {
        let expected = "HMAC-SHA256 Credential=AKLTexample/20261009/cn-beijing/ark/request, SignedHeaders=content-type;host;x-content-sha256;x-date, Signature=deb80c0cd8bd77768ca40f6d47c7204621c0994428f6ab77e23b76e15dc4c047";
        let at = hofund_plugin_sdk::time::parse_rfc3339("2026-10-09T08:30:15Z").expect("time");
        assert_eq!(
            volc_signature(
                "AKLTexample",
                "c2VjcmV0LWV4YW1wbGU=",
                "cn-beijing",
                "GetCodingPlanUsage",
                at
            ),
            expected
        );

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(query_param("Action", "GetCodingPlanUsage"))
            .and(header_exists("x-date"))
            .and(query_param("Version", "2024-01-01"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ResponseMetadata": {"RequestId": "r1"},
                "Result": {"Status": "ok", "QuotaUsage": [
                    {"Level": "session", "Percent": 10.5, "ResetTimestamp": 1_758_100_000},
                    {"Level": "weekly", "Percent": 20.25, "ResetTimestamp": 1_758_200_000},
                    {"Level": "monthly", "Percent": "30.75", "ResetTimestamp": 1_758_300_000}
                ]}
            })))
            .mount(&server)
            .await;
        let (_root, host) = host();
        let cards = crate::control_plans::read_volcengine(
            &query(),
            &host,
            &format!("{}/", server.uri()),
            "GetCodingPlanUsage",
            "Coding Plan",
            "cn-beijing",
        )
        .await
        .expect("Coding Plan");
        assert_eq!(cards[0].windows().len(), 3);
        assert_eq!(cards[0].windows()[0].used(), 10.5);
        assert_eq!(cards[0].windows()[2].name(), "Month");

        Mock::given(method("POST"))
            .and(path("/"))
            .and(query_param("Action", "GetAFPUsage"))
            .and(header_exists("x-date"))
            .and(query_param("Version", "2024-01-01"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ResponseMetadata": {"RequestId": "r2"},
                "Result": {"Tier": "Lite", "AFPFiveHour": {"Quota": 100, "Used": 42, "ResetTime": 1_790_000_000_000_i64}, "AFPWeekly": {"Used": "30", "Total": "120", "ResetTimestamp": 1_790_000_000_i64}}
            })))
            .mount(&server)
            .await;
        let agent = crate::control_plans::read_volcengine(
            &query(),
            &host,
            &format!("{}/", server.uri()),
            "GetAFPUsage",
            "Agent Plan",
            "cn-shanghai",
        )
        .await
        .expect("Agent Plan");
        assert_eq!(agent[0].plan(), "Agent Plan Lite");
        assert_eq!(agent[0].windows()[0].amount(), 42.0);
        assert_eq!(agent[0].windows()[1].used(), 25.0);
    });
}

#[test]
fn p9_tencent_signs_lists_team_plans_and_reads_cycle_windows() {
    hofund_kit_upstream::block_on(async {
        let payload = br#"{"Limit": 1, "Filters": [{"Values": ["\u672a\u547d\u540d"], "Name": "instance-name"}]}"#;
        let id = format!("AKID{}", "*".repeat(32));
        let signature = tc3_signature(
            &id,
            &"*".repeat(32),
            "cvm",
            "cvm.tencentcloudapi.com",
            "DescribeInstances",
            payload,
            UNIX_EPOCH + Duration::from_secs(1_551_113_065),
        );
        assert!(
            signature.ends_with("10b1a37a7301a02ca19a647ad722d5e43b4b3cff309d421d85b46093f6ab6c4f"),
            "{signature}"
        );

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("x-tc-action", "DescribeTokenPlanList"))
            .and(header("x-tc-version", "2026-03-22"))
            .and(header("x-tc-region", "ap-guangzhou"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"Response": {"TokenPlanSet": [{
                "TeamId": "team-a", "Name": "alpha", "Status": "enable", "ProductType": "enterprise-auto"
            }]}})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("x-tc-action", "DescribeTokenPlan"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"Response": {
                "TeamId": "team-a", "Name": "alpha", "Status": "enable", "ProductType": "enterprise-auto",
                "PackageInfo": {"TotalQuota": "1000000", "TotalUsed": "100000", "CycleQuota": "1000000", "CycleUnit": "month", "StartTime": "2026-04-01T00:00:00Z", "ExpireTime": "2027-04-01T00:00:00Z", "CurrentCycle": 1},
                "TokenSummary": {"CycleStartTime": "2026-04-01T00:00:00+08:00", "CycleEndTime": "2026-05-01T00:00:00+08:00"}
            }})))
            .mount(&server)
            .await;
        let (_root, host) = host();
        let cards = crate::control_plans::read_tencent(
            &query(),
            &host,
            &format!("{}/", server.uri()),
            "ap-guangzhou",
        )
        .await
        .expect("Token Plan");
        let window = &cards[0].windows()[0];
        assert_eq!(window.name(), "Month");
        assert_eq!(window.used(), 10.0);
        assert_eq!(window.amount(), 100_000.0);
        assert_eq!(window.limit(), 1_000_000.0);
        assert_eq!(window.unit(), "tokens");
        assert_eq!(
            window.resets_at(),
            hofund_plugin_sdk::time::parse_rfc3339("2026-05-01T00:00:00+08:00")
        );
    });
}

#[test]
fn p10_source_selection_covers_every_served_vendor_and_key_plan_urls() {
    let cases = [
        ("https://open.bigmodel.cn/api/coding/paas/v4", "Zhipu"),
        ("https://api.z.ai/api/coding/paas/v4", "Zhipu"),
        ("https://api.kimi.com/coding/v1", "Kimi"),
        ("https://api.kimi.ai/coding", "Kimi"),
        ("https://opencode.ai/zen/go/v1", "OpenCode"),
        ("https://opencode.ai/inference/go/openai/v1", "OpenCode"),
        ("https://api.commandcode.ai/provider/v1", "CommandCode"),
        ("https://api.minimax.cn/v1", "MiniMax"),
        ("https://api.minimaxi.com/v1", "MiniMax"),
        ("https://ollama.com/v1", "Ollama"),
        ("https://api.stepfun.ai/step_plan/v1", "StepFun"),
        (
            "https://ark.cn-beijing.volces.com/api/coding/v3",
            "Volcengine",
        ),
        (
            "https://ark.cn-shanghai.volces.com/api/plan/v3",
            "Volcengine",
        ),
        ("https://tokenhub.tencentmaas.com/plan/v3", "Tencent"),
        ("https://tokenhub-intl.tencentmaas.com/plan/v3", "Tencent"),
    ];
    for (base, expected) in cases {
        let query = PlanQuery::new(vec![base.to_owned()], "key");
        let source = crate::source(&query).unwrap_or_else(|| panic!("no source for {base}"));
        assert!(
            format!("{source:?}").contains(expected),
            "{base}: {source:?}"
        );
    }
    for base in [
        "https://api.deepseek.com/v1",
        "https://open.bigmodel.cn/api/paas/v4",
        "https://opencode.ai/zen/v1",
        "https://ollama.com.evil.test/v1",
        "http://localhost:11434/v1",
        "https://ark.cn-beijing.volces.com/api/v3",
        "https://tokenhub.tencentmaas.com/v1",
        "https://api.lkeap.cloud.tencent.com/plan/v3",
    ] {
        let query = PlanQuery::new(vec![base.to_owned()], "key");
        if base.contains("open.bigmodel") {
            assert!(crate::source(&query).is_some());
        } else {
            assert!(crate::source(&query).is_none(), "{base}");
        }
    }
}
