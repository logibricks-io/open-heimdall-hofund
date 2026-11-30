//! Group hand-on to members left out for guessed rests (D-265).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::stream;
use hofund_ir::{ContentPart, Message, Request, Response, Role, StreamEvent, TextDelta};
use hofund_plugin_api::{MemberId, MemberKey, PluginError, PresetId};
use hofund_router::affinity::{AffinityState, CacheUsage, Conversation, Stays};
use hofund_router::{
    Completion, CooldownPolicy, Cooldowns, FailoverPolicy, Hop, Member, Route, Router, WaitHook,
};

#[derive(Clone, Copy)]
enum Reply {
    Unary,
    Status(u16, &'static str),
    StatusAdvance(u16, &'static str, u64),
    StatusThenUnary(u16, &'static str),
    StatusTwiceThenUnary(u16, &'static str),
    SkipPlugin(u16),
    StreamStatus(u16),
    StreamOk,
    Quota,
    Credit,
    Timeout,
    Connect,
    /// First call is the status. The next call is a quota refusal.
    StatusThenQuota(u16, &'static str),
    /// First call is the status. The next call is a credit refusal.
    StatusThenCredit(u16, &'static str),
}

struct Fake {
    id: &'static str,
    member_id: MemberId,
    seen: Arc<Mutex<Vec<&'static str>>>,
    another: Arc<Mutex<Vec<bool>>>,
    now: Arc<Mutex<Instant>>,
    reply: Reply,
    hits: AtomicUsize,
}

#[async_trait]
impl Member for Fake {
    fn id(&self) -> &MemberId {
        &self.member_id
    }

    fn route_id(&self) -> &str {
        self.id
    }

    fn plugin_id(&self) -> &str {
        if self.id.starts_with("shared-") {
            "shared"
        } else {
            ""
        }
    }

    fn protocol(&self) -> &str {
        "test"
    }

    async fn execute(&self, request: Request, _inbound: &str) -> Result<Completion, PluginError> {
        self.seen.lock().expect("seen").push(self.id);
        self.another.lock().expect("another").push(
            request
                .extensions
                .get(hofund_plugin_api::ANOTHER_ROUTING_CANDIDATE)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        );
        let hit = self.hits.fetch_add(1, Ordering::SeqCst);
        match self.reply {
            Reply::Unary => Ok(Completion::Unary(Box::new(answer()))),
            Reply::Status(status, message) => Err(PluginError::status_error(status, message)),
            Reply::StatusAdvance(status, message, seconds) => {
                *self.now.lock().expect("clock") += Duration::from_secs(seconds);
                Err(PluginError::status_error(status, message))
            }
            Reply::StatusThenUnary(status, message) if hit == 0 => {
                Err(PluginError::status_error(status, message))
            }
            Reply::StatusThenUnary(_, _) => Ok(Completion::Unary(Box::new(answer()))),
            Reply::StatusTwiceThenUnary(status, message) if hit < 2 => {
                Err(PluginError::status_error(status, message))
            }
            Reply::StatusTwiceThenUnary(_, _) => Ok(Completion::Unary(Box::new(answer()))),
            Reply::SkipPlugin(status) => {
                Err(PluginError::status_error(status, "skip this plugin")
                    .skip_failover_same_plugin())
            }
            Reply::StatusThenQuota(status, message) if hit == 0 => {
                Err(PluginError::status_error(status, message))
            }
            Reply::StatusThenQuota(_, _) => Err(PluginError::quota_status(429, "quota exhausted")),
            Reply::StatusThenCredit(status, message) if hit == 0 => {
                Err(PluginError::status_error(status, message))
            }
            Reply::StatusThenCredit(_, _) => {
                Err(PluginError::credit_status(402, "credit exhausted"))
            }
            Reply::StreamStatus(status) => Ok(Completion::Stream(Box::pin(stream::iter([Err(
                PluginError::status_error(status, "before content"),
            )])))),
            Reply::StreamOk => Ok(Completion::Stream(Box::pin(stream::iter([Ok(
                text_event("ok"),
            )])))),
            Reply::Quota => Err(PluginError::quota_status(429, "quota exhausted")),
            Reply::Credit => Err(PluginError::credit_status(402, "credit exhausted")),
            Reply::Timeout => Err(PluginError::timeout("slow first token")),
            Reply::Connect => Err(PluginError::connect("connection failed")),
        }
    }
}

fn answer() -> Response {
    let mut message = Message::new(Role::Assistant);
    message.content.push(ContentPart::text("ok"));
    Response::new(message)
}

fn text_event(text: &str) -> StreamEvent {
    StreamEvent::TextDelta(TextDelta {
        index: 0,
        text: text.to_owned(),
        extensions: hofund_ir::Extensions::new(),
    })
}

fn member_id(id: &'static str) -> MemberId {
    MemberId::from_preset(PresetId::from_static(id), MemberKey::from_static("row"))
}

#[derive(Clone, Copy)]
enum Rest {
    Rate,
    Outage,
    Slow,
    Overload,
    Quota,
    Credit,
    Key,
    RetryRate,
    RetryOutage,
}

struct Fixture {
    now: Arc<Mutex<Instant>>,
    book: Arc<Cooldowns>,
    seen: Arc<Mutex<Vec<&'static str>>>,
    another: Arc<Mutex<Vec<bool>>>,
}

impl Fixture {
    fn new() -> Self {
        let now = Arc::new(Mutex::new(Instant::now()));
        let clock = Arc::clone(&now);
        Self {
            now,
            book: Arc::new(Cooldowns::with_clock(
                CooldownPolicy::default(),
                Arc::new(move || *clock.lock().expect("clock")),
            )),
            seen: Arc::new(Mutex::new(Vec::new())),
            another: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn rest(&self, id: &'static str, rest: Rest) {
        self.rest_now(id, rest);
        self.advance(10);
    }

    fn rest_now(&self, id: &'static str, rest: Rest) {
        let error = match rest {
            Rest::Rate => PluginError::status_error(429, "too many requests"),
            Rest::Outage => PluginError::status_error(503, "unavailable"),
            Rest::Slow => PluginError::timeout("slow first token"),
            Rest::Overload => PluginError::status_error(529, "overloaded"),
            Rest::Quota => PluginError::quota_status(429, "quota exhausted"),
            Rest::Credit => PluginError::credit_status(402, "credit exhausted"),
            Rest::Key => PluginError::status_error(401, "bad key"),
            Rest::RetryRate => PluginError::status_error(429, "too many requests")
                .with_retry_after(Duration::from_secs(120)),
            Rest::RetryOutage => PluginError::status_error(503, "unavailable")
                .with_retry_after(Duration::from_secs(120)),
        };
        self.book
            .record_failure_for_model(&member_id(id), "demo", &error)
            .expect("rest");
    }

    fn advance(&self, seconds: u64) {
        *self.now.lock().expect("clock") += Duration::from_secs(seconds);
    }

    fn router(&self, replies: &[(&'static str, Reply)]) -> Router {
        self.router_with_stays(replies, Stays::Auto)
    }

    fn router_with_stays(&self, replies: &[(&'static str, Reply)], stays: Stays) -> Router {
        self.router_config(replies, stays, false)
    }

    fn patient_router(&self, replies: &[(&'static str, Reply)]) -> Router {
        self.router_config(replies, Stays::Auto, true)
    }

    fn router_config(
        &self,
        replies: &[(&'static str, Reply)],
        stays: Stays,
        default_patience: bool,
    ) -> Router {
        let hops = replies
            .iter()
            .map(|(id, reply)| {
                Hop::new(Arc::new(Fake {
                    id,
                    member_id: member_id(id),
                    seen: Arc::clone(&self.seen),
                    another: Arc::clone(&self.another),
                    now: Arc::clone(&self.now),
                    reply: *reply,
                    hits: AtomicUsize::new(0),
                }) as Arc<dyn Member>)
            })
            .collect();
        let route = Route::new(hops).with_routing("order").with_stays(stays);
        let route = if default_patience {
            route
        } else {
            route.with_patience(None)
        };
        Router::from_routes(
            BTreeMap::from([("demo".to_owned(), route)]),
            FailoverPolicy::default(),
        )
        .with_cooldowns(Arc::clone(&self.book))
    }

    fn fit_router(&self, replies: &[(&'static str, Reply, Option<u64>)]) -> Router {
        let hops = replies
            .iter()
            .map(|(id, reply, window)| {
                let mut hop = Hop::new(Arc::new(Fake {
                    id,
                    member_id: member_id(id),
                    seen: Arc::clone(&self.seen),
                    another: Arc::clone(&self.another),
                    now: Arc::clone(&self.now),
                    reply: *reply,
                    hits: AtomicUsize::new(0),
                }) as Arc<dyn Member>);
                hop.context_window = *window;
                hop
            })
            .collect();
        Router::from_routes(
            BTreeMap::from([("demo".to_owned(), Route::new(hops).with_routing("fit"))]),
            FailoverPolicy::default(),
        )
        .with_cooldowns(Arc::clone(&self.book))
    }

    fn clear_seen(&self) {
        self.seen.lock().expect("seen").clear();
    }

    fn clear_another(&self) {
        self.another.lock().expect("another").clear();
    }

    fn seen(&self) -> Vec<&'static str> {
        self.seen.lock().expect("seen").clone()
    }

    fn another(&self) -> Vec<bool> {
        self.another.lock().expect("another").clone()
    }
}

async fn dispatch(router: &Router) -> Result<hofund_router::Routed, hofund_router::RouterError> {
    router.dispatch(&Request::new("demo"), "test").await
}

fn long_request() -> Request {
    let mut request = Request::new("demo");
    let mut message = Message::new(Role::User);
    message.content.push(ContentPart::text("x".repeat(20_000)));
    request.messages.push(message);
    request
}

struct ImmediateWait {
    now: Arc<Mutex<Instant>>,
    waits: Arc<Mutex<Vec<Duration>>>,
}

impl WaitHook for ImmediateWait {
    fn wait(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.waits.lock().expect("waits").push(duration);
        *self.now.lock().expect("clock") += duration;
        Box::pin(async {})
    }

    fn now(&self) -> Instant {
        *self.now.lock().expect("clock")
    }
}

#[tokio::test]
async fn d265_patience_replans_busy_probe_after_hand_on() {
    for (probe, handed, upstream, expected) in [
        (
            Reply::StatusTwiceThenUnary(503, "unavailable"),
            Reply::StatusThenUnary(503, "unavailable"),
            "second",
            vec!["first", "second", "first", "second"],
        ),
        (
            Reply::StatusThenUnary(503, "unavailable"),
            Reply::Quota,
            "first",
            vec!["first", "second", "first"],
        ),
    ] {
        let fixture = Fixture::new();
        fixture.rest("first", Rest::Rate);
        fixture.rest("second", Rest::Rate);
        let router = fixture.patient_router(&[("first", probe), ("second", handed)]);
        let waits = Arc::new(Mutex::new(Vec::new()));
        let wait = Arc::new(ImmediateWait {
            now: Arc::clone(&fixture.now),
            waits: Arc::clone(&waits),
        });
        let routed = router
            .dispatch_with_wait(&Request::new("demo"), "test", None, Some(wait))
            .await
            .expect("busy members share the replan round");
        assert_eq!(routed.upstream_id, upstream);
        assert_eq!(fixture.seen(), expected);
        assert_eq!(
            waits.lock().expect("waits").as_slice(),
            [Duration::from_secs(2)]
        );
    }
}

#[tokio::test]
async fn d265_probe_with_only_ineligible_companion_starts_guard() {
    let fixture = Fixture::new();
    fixture.rest("first", Rest::Rate);
    fixture.rest("second", Rest::Quota);
    let first_router = fixture.router(&[
        ("first", Reply::Status(401, "bad key")),
        ("second", Reply::Unary),
    ]);
    assert!(dispatch(&first_router).await.is_err());
    assert_eq!(fixture.seen(), ["first"]);

    fixture.rest("third", Rest::Overload);
    let next_router = fixture.router(&[
        ("first", Reply::Unary),
        ("second", Reply::Unary),
        ("third", Reply::Status(503, "unavailable")),
    ]);
    fixture.clear_seen();
    assert!(dispatch(&next_router).await.is_err());
    assert_eq!(fixture.seen(), ["third"]);
}

#[tokio::test]
async fn d265_ready_member_keeps_recent_resting_ask_guard() {
    let fixture = Fixture::new();
    fixture.rest_now("first", Rest::Rate);
    fixture.rest_now("second", Rest::Quota);
    fixture.advance(25);
    fixture.rest_now("third", Rest::Overload);
    fixture.advance(25);
    let first_router = fixture.router(&[
        ("first", Reply::Status(401, "bad key")),
        ("second", Reply::Unary),
    ]);
    assert!(dispatch(&first_router).await.is_err());
    assert_eq!(fixture.seen(), ["first"]);

    fixture.advance(4);
    let next_router = fixture.router(&[
        ("first", Reply::Unary),
        ("second", Reply::Unary),
        ("third", Reply::StatusAdvance(503, "unavailable", 7)),
    ]);
    fixture.clear_seen();
    assert!(dispatch(&next_router).await.is_err());
    assert_eq!(fixture.seen(), ["third"]);
}

#[tokio::test]
async fn d265_fit_applies_windows_to_left_out_members() {
    let fixture = Fixture::new();
    fixture.rest("mid", Rest::Rate);
    fixture.rest("wide", Rest::Rate);
    fixture.rest("small", Rest::Rate);
    let router = fixture.fit_router(&[
        ("small", Reply::Unary, Some(4_000)),
        ("mid", Reply::Status(401, "bad key"), Some(100_000)),
        ("wide", Reply::Quota, Some(1_000_000)),
    ]);
    assert!(router.dispatch(&long_request(), "test").await.is_err());
    assert_eq!(fixture.seen(), ["mid", "wide"]);
}

#[tokio::test]
async fn d313_fit_outage_asks_a_rate_resting_member_despite_its_window() {
    let fixture = Fixture::new();
    fixture.rest("mid", Rest::Rate);
    fixture.rest("small", Rest::Rate);
    let router = fixture.fit_router(&[
        ("small", Reply::Unary, Some(4_000)),
        ("mid", Reply::Status(500, "failed"), Some(100_000)),
    ]);
    router
        .dispatch(&long_request(), "test")
        .await
        .expect("the outage asks the left-out member");
    assert_eq!(fixture.seen(), ["mid", "small"]);
}

#[tokio::test]
async fn d265_fit_does_not_call_a_large_window_guessed_quota_member() {
    let fixture = Fixture::new();
    fixture.rest("probe", Rest::Rate);
    fixture.rest("quota", Rest::Quota);
    let router = fixture.fit_router(&[
        ("probe", Reply::Status(503, "unavailable"), Some(4_000)),
        ("quota", Reply::Unary, Some(1_000_000)),
    ]);
    assert!(router.dispatch(&long_request(), "test").await.is_err());
    assert_eq!(fixture.seen(), ["probe"]);
}

#[tokio::test]
async fn d265_replan_quota_asks_the_too_small_member() {
    for (label, hand_rest, second) in [
        (
            "guarded-rate",
            Rest::Rate,
            Reply::StatusThenQuota(503, "unavailable"),
        ),
        (
            "guarded-outage",
            Rest::Outage,
            Reply::StatusThenQuota(503, "unavailable"),
        ),
        (
            "guarded-slow",
            Rest::Slow,
            Reply::StatusThenQuota(503, "unavailable"),
        ),
        (
            "guarded-rate-credit",
            Rest::Rate,
            Reply::StatusThenCredit(503, "unavailable"),
        ),
    ] {
        let fixture = Fixture::new();
        fixture.rest("hand", hand_rest);
        fixture.rest("hold", Rest::Quota);
        let primer = fixture.router(&[
            ("hand", Reply::Status(401, "bad key")),
            ("hold", Reply::Unary),
        ]);
        assert!(dispatch(&primer).await.is_err(), "{label}");
        assert_eq!(fixture.seen(), ["hand"], "{label}");

        fixture.rest("probe", Rest::Overload);
        let router = fixture.fit_router(&[
            ("tiny", Reply::Unary, Some(4_000)),
            ("probe", second, Some(100_000)),
            ("hand", Reply::Unary, Some(100_000)),
        ]);
        let wait = Arc::new(ImmediateWait {
            now: Arc::clone(&fixture.now),
            waits: Arc::new(Mutex::new(Vec::new())),
        });
        fixture.clear_seen();
        let routed = router
            .dispatch_with_wait(&long_request(), "test", None, Some(wait))
            .await
            .unwrap_or_else(|error| panic!("{label}: {error}"));
        assert_eq!(routed.upstream_id, "tiny", "{label}");
        assert_eq!(fixture.seen(), ["probe", "probe", "tiny"], "{label}");
    }
}

#[tokio::test]
async fn d265_last_resort_excludes_ineligible_rests() {
    for rest in [Rest::Key, Rest::RetryRate, Rest::RetryOutage] {
        let fixture = Fixture::new();
        fixture.rest("probe", Rest::Rate);
        fixture.rest("small", rest);
        let router = fixture.fit_router(&[
            ("small", Reply::Unary, Some(4_000)),
            ("probe", Reply::Quota, Some(1_000_000)),
        ]);
        assert!(router.dispatch(&long_request(), "test").await.is_err());
        assert_eq!(fixture.seen(), ["probe"]);
    }
}

#[tokio::test]
async fn d265_last_resort_honors_recent_resting_ask() {
    let fixture = Fixture::new();
    fixture.rest("small", Rest::Rate);
    fixture.rest("hold", Rest::Quota);
    let primer = fixture.router(&[
        ("small", Reply::Status(401, "bad key")),
        ("hold", Reply::Unary),
    ]);
    assert!(dispatch(&primer).await.is_err());

    fixture.rest("probe", Rest::Overload);
    let router = fixture.fit_router(&[
        ("small", Reply::Unary, Some(4_000)),
        ("probe", Reply::Quota, Some(1_000_000)),
    ]);
    fixture.clear_seen();
    assert!(router.dispatch(&long_request(), "test").await.is_err());
    assert_eq!(fixture.seen(), ["probe"]);
}

#[tokio::test]
async fn d265_skipped_plugin_is_not_a_hand_on_candidate() {
    let fixture = Fixture::new();
    fixture.rest("probe", Rest::Overload);
    fixture.rest("shared-hand", Rest::Rate);
    let router = fixture.router(&[
        ("shared-blocker", Reply::SkipPlugin(503)),
        ("probe", Reply::Status(503, "unavailable")),
        ("shared-hand", Reply::Unary),
    ]);
    assert!(dispatch(&router).await.is_err());
    assert_eq!(fixture.seen(), ["shared-blocker", "probe"]);
    assert_eq!(fixture.another(), [true, false]);
}

#[tokio::test]
async fn d265_another_candidate_skips_unaccepted_hand_on() {
    let fixture = Fixture::new();
    fixture.rest("probe", Rest::Rate);
    fixture.rest("hand", Rest::Outage);
    let router = fixture.router(&[
        ("probe", Reply::Status(401, "bad key")),
        ("hand", Reply::Unary),
    ]);
    assert!(dispatch(&router).await.is_err());
    assert_eq!(fixture.seen(), ["probe"]);
    assert_eq!(fixture.another(), [false]);

    let fixture = Fixture::new();
    fixture.rest("hand", Rest::Rate);
    fixture.rest("hold", Rest::Quota);
    let primer = fixture.router(&[
        ("hand", Reply::Status(503, "unavailable")),
        ("hold", Reply::Unary),
    ]);
    assert!(dispatch(&primer).await.is_err());
    assert_eq!(fixture.seen(), ["hand"]);

    fixture.rest("probe", Rest::Overload);
    let router = fixture.router(&[
        ("probe", Reply::Status(503, "unavailable")),
        ("hand", Reply::Unary),
        ("hold", Reply::Unary),
    ]);
    fixture.clear_seen();
    fixture.clear_another();
    assert!(dispatch(&router).await.is_err());
    assert_eq!(fixture.seen(), ["probe"]);
    assert_eq!(fixture.another(), [false]);
}

#[tokio::test]
async fn d265_rate_rest_accepts_any_member_failure() {
    let cases = [
        ("401", Reply::Status(401, "bad key")),
        ("402", Reply::Credit),
        ("403", Reply::Status(403, "forbidden")),
        ("404", Reply::Status(404, "model missing")),
        ("quota 429", Reply::Quota),
        ("plain 429", Reply::Status(429, "too many requests")),
        ("500", Reply::Status(500, "failed")),
        ("503", Reply::Status(503, "unavailable")),
        ("504", Reply::Status(504, "slow first token")),
        ("timeout", Reply::Timeout),
        ("connect", Reply::Connect),
    ];
    for (name, failure) in cases {
        let fixture = Fixture::new();
        fixture.rest("first", Rest::Rate);
        fixture.rest("second", Rest::Rate);
        let router = fixture.router(&[("first", failure), ("second", Reply::Unary)]);
        let routed = dispatch(&router).await.expect(name);
        assert_eq!(routed.upstream_id, "second", "{name}");
        assert_eq!(fixture.seen(), ["first", "second"], "{name}");
    }
}

#[tokio::test]
async fn d265_outage_slow_and_overload_rests_accept_only_momentary_failures() {
    let cases = [
        ("500", Reply::Status(500, "failed"), true),
        ("503", Reply::Status(503, "unavailable"), true),
        ("504", Reply::Status(504, "slow first token"), true),
        ("529", Reply::Status(529, "overloaded"), true),
        ("429", Reply::Status(429, "too many requests"), true),
        ("timeout", Reply::Timeout, true),
        ("connect", Reply::Connect, true),
        ("401", Reply::Status(401, "bad key"), false),
        ("402", Reply::Credit, false),
        ("403", Reply::Status(403, "forbidden"), false),
        ("404", Reply::Status(404, "model missing"), false),
        ("quota", Reply::Quota, false),
    ];
    for rest in [Rest::Outage, Rest::Slow, Rest::Overload] {
        for (name, failure, expected) in cases {
            let fixture = Fixture::new();
            fixture.rest(
                "first",
                if matches!(rest, Rest::Overload) {
                    Rest::Overload
                } else {
                    Rest::Rate
                },
            );
            fixture.rest("second", rest);
            let router = fixture.router(&[("first", failure), ("second", Reply::Unary)]);
            let result = dispatch(&router).await;
            assert_eq!(result.is_ok(), expected, "{name}");
            let expected_seen: &[&str] = if expected {
                &["first", "second"]
            } else {
                &["first"]
            };
            assert_eq!(fixture.seen(), expected_seen, "{name}");
        }
    }
}

#[tokio::test]
async fn d265_request_failures_do_not_hand_on() {
    for rest in [Rest::Rate, Rest::Outage] {
        for failure in [
            Reply::Status(400, "invalid request"),
            Reply::Status(400, "context length exceeded: too many tokens"),
            Reply::Status(413, "request body too large"),
        ] {
            let fixture = Fixture::new();
            fixture.rest("first", Rest::Rate);
            fixture.rest("second", rest);
            let router = fixture.router(&[("first", failure), ("second", Reply::Unary)]);
            assert!(dispatch(&router).await.is_err());
            assert_eq!(fixture.seen(), ["first"]);
        }
    }
}

#[tokio::test]
async fn d265_longer_rests_stay_out() {
    for rest in [
        Rest::Quota,
        Rest::Credit,
        Rest::Key,
        Rest::RetryRate,
        Rest::RetryOutage,
    ] {
        let fixture = Fixture::new();
        fixture.rest("first", Rest::Rate);
        fixture.rest("second", rest);
        let router = fixture.router(&[
            ("first", Reply::Status(503, "unavailable")),
            ("second", Reply::Unary),
        ]);
        assert!(dispatch(&router).await.is_err());
        assert_eq!(fixture.seen(), ["first"]);
    }
}

#[tokio::test]
async fn d265_left_out_members_are_asked_soonest_first() {
    let fixture = Fixture::new();
    fixture.rest("first", Rest::Rate);
    fixture.rest("third", Rest::Rate);
    fixture.rest("second", Rest::Rate);
    let router = fixture.router(&[
        ("first", Reply::Status(503, "unavailable")),
        ("second", Reply::Unary),
        ("third", Reply::Unary),
    ]);
    let routed = dispatch(&router).await.expect("hand-on");
    assert_eq!(routed.upstream_id, "third");
    assert_eq!(fixture.seen(), ["first", "third"]);
}

#[tokio::test]
async fn d265_each_last_failure_asks_one_more_left_out_member() {
    let fixture = Fixture::new();
    fixture.rest("first", Rest::Rate);
    fixture.rest("second", Rest::Rate);
    fixture.rest("third", Rest::Rate);
    let router = fixture.router(&[
        ("first", Reply::Status(503, "unavailable")),
        ("second", Reply::Status(503, "unavailable")),
        ("third", Reply::Unary),
    ]);
    let routed = dispatch(&router).await.expect("second hand-on");
    assert_eq!(routed.upstream_id, "third");
    assert_eq!(fixture.seen(), ["first", "second", "third"]);
}

#[tokio::test]
async fn d265_probe_marks_hand_on_as_another_routing_candidate() {
    let fixture = Fixture::new();
    fixture.rest("first", Rest::Rate);
    fixture.rest("second", Rest::Rate);
    let router = fixture.router(&[
        ("first", Reply::Status(503, "unavailable")),
        ("second", Reply::Unary),
    ]);
    dispatch(&router).await.expect("hand-on");
    assert_eq!(fixture.another(), [true, false]);
}

#[tokio::test]
async fn d265_non_hand_on_rests_do_not_mark_another_candidate() {
    for rest in [
        Rest::Quota,
        Rest::Credit,
        Rest::Key,
        Rest::RetryRate,
        Rest::RetryOutage,
    ] {
        let fixture = Fixture::new();
        fixture.rest("first", Rest::Rate);
        fixture.rest("second", rest);
        let router = fixture.router(&[("first", Reply::Unary), ("second", Reply::Unary)]);
        dispatch(&router).await.expect("probe answer");
        assert_eq!(fixture.seen(), ["first"]);
        assert_eq!(fixture.another(), [false]);
    }
}

#[tokio::test]
async fn d265_stream_failure_before_content_hands_on() {
    let fixture = Fixture::new();
    fixture.rest("first", Rest::Rate);
    fixture.rest("second", Rest::Outage);
    let router = fixture.router(&[
        ("first", Reply::StreamStatus(503)),
        ("second", Reply::StreamOk),
    ]);
    let routed = dispatch(&router).await.expect("stream hand-on");
    assert_eq!(routed.upstream_id, "second");
    assert_eq!(fixture.seen(), ["first", "second"]);
}

#[tokio::test]
async fn d265_momentary_failure_asks_member_whose_rest_expired() {
    let fixture = Fixture::new();
    fixture.rest("first", Rest::Rate);
    fixture.rest("second", Rest::Rate);
    let router = fixture.router(&[
        ("first", Reply::StatusAdvance(503, "unavailable", 55)),
        ("second", Reply::Unary),
    ]);
    let routed = dispatch(&router).await.expect("ready member answers");
    assert_eq!(routed.upstream_id, "second");
    assert_eq!(fixture.seen(), ["first", "second"]);
}

#[tokio::test]
async fn d265_guarded_member_remains_available_when_guard_expires() {
    let fixture = Fixture::new();
    fixture.rest("hand", Rest::Rate);
    fixture.rest("hold", Rest::Quota);
    let primer = fixture.router(&[
        ("hand", Reply::Status(503, "unavailable")),
        ("hold", Reply::Unary),
    ]);
    assert!(dispatch(&primer).await.is_err());

    fixture.rest("probe", Rest::Overload);
    let router = fixture.router(&[
        ("probe", Reply::StatusAdvance(503, "unavailable", 31)),
        ("hand", Reply::Unary),
        ("hold", Reply::Unary),
    ]);
    fixture.clear_seen();
    let routed = dispatch(&router)
        .await
        .expect("expired guard allows hand-on");
    assert_eq!(routed.upstream_id, "hand");
    assert_eq!(fixture.seen(), ["probe", "hand"]);
}

#[tokio::test]
async fn d265_expired_hand_on_failure_starts_no_new_guard() {
    let fixture = Fixture::new();
    fixture.rest("hand", Rest::Rate);
    fixture.rest("probe", Rest::Overload);
    let router = fixture.router(&[
        ("probe", Reply::StatusAdvance(503, "unavailable", 45)),
        ("hand", Reply::Status(503, "unavailable")),
    ]);
    assert!(dispatch(&router).await.is_err());
    assert_eq!(fixture.seen(), ["probe", "hand"]);

    fixture.rest_now("hand", Rest::Outage);
    fixture.rest_now("third", Rest::Overload);
    fixture.advance(10);
    let next = fixture.router(&[
        ("hand", Reply::Unary),
        ("third", Reply::Status(503, "unavailable")),
    ]);
    fixture.clear_seen();
    let routed = dispatch(&next).await.expect("no guard from an expired ask");
    assert_eq!(routed.upstream_id, "hand");
    assert_eq!(fixture.seen(), ["third", "hand"]);
}

#[tokio::test]
async fn d265_resting_member_gets_no_other_hand_on_for_thirty_seconds() {
    let fixture = Fixture::new();
    fixture.rest("first", Rest::Outage);
    fixture.rest("second", Rest::Outage);
    let router = fixture.router(&[
        ("first", Reply::Status(503, "unavailable")),
        ("second", Reply::Status(503, "unavailable")),
    ]);

    assert!(dispatch(&router).await.is_err());
    assert_eq!(fixture.seen(), ["first", "second"]);

    fixture.clear_seen();
    assert!(dispatch(&router).await.is_err());
    assert_eq!(fixture.seen(), ["first"]);

    fixture.advance(29);
    fixture.clear_seen();
    assert!(dispatch(&router).await.is_err());
    assert_eq!(fixture.seen(), ["first"]);

    fixture.advance(1);
    fixture.clear_seen();
    assert!(dispatch(&router).await.is_err());
    assert_eq!(fixture.seen(), ["first", "second"]);
}

#[tokio::test]
async fn d265_soonest_probe_counts_toward_the_guard_across_snapshots() {
    let fixture = Fixture::new();
    fixture.rest("first", Rest::Overload);
    fixture.rest("second", Rest::Rate);
    let first_router = fixture.router(&[
        ("first", Reply::Status(503, "unavailable")),
        ("second", Reply::Unary),
    ]);
    dispatch(&first_router).await.expect("first answer");
    assert_eq!(fixture.seen(), ["first", "second"]);

    fixture.advance(5);
    fixture.rest("first", Rest::Outage);
    fixture.rest("third", Rest::Quota);
    let next_router = fixture.router(&[
        ("first", Reply::Unary),
        ("second", Reply::Status(503, "unavailable")),
        ("third", Reply::Unary),
    ]);
    fixture.clear_seen();
    assert!(dispatch(&next_router).await.is_err());
    assert_eq!(fixture.seen(), ["second"]);

    fixture.advance(5);
    fixture.clear_seen();
    dispatch(&next_router).await.expect("guard elapsed");
    assert_eq!(fixture.seen(), ["second", "first"]);
}

#[tokio::test]
async fn d265_success_releases_the_hand_on_guard() {
    let fixture = Fixture::new();
    fixture.rest("first", Rest::Outage);
    fixture.rest("second", Rest::Outage);
    let router = fixture.router(&[
        ("first", Reply::Status(503, "unavailable")),
        ("second", Reply::Unary),
    ]);

    dispatch(&router).await.expect("first answer");
    fixture
        .book
        .record_success_for_model(&member_id("second"), "demo");
    fixture.clear_seen();
    dispatch(&router).await.expect("second answer");
    assert_eq!(fixture.seen(), ["first", "second"]);
}

#[tokio::test]
async fn d265_strict_stay_never_hands_on_to_another_member() {
    for rest in [Rest::Rate, Rest::Outage] {
        let fixture = Fixture::new();
        fixture.rest("first", Rest::Rate);
        fixture.rest("second", rest);
        let state = AffinityState::in_memory();
        state.answered(
            "demo|session",
            "preset:first:row",
            "demo",
            1,
            CacheUsage::default(),
        );
        let router = fixture
            .router_with_stays(
                &[
                    ("first", Reply::Status(503, "unavailable")),
                    ("second", Reply::Unary),
                ],
                Stays::Strict,
            )
            .with_affinity(state);
        let conversation = Conversation::new("demo|session", 2, false);
        let result = router
            .dispatch_with_context(&Request::new("demo"), "test", Some(&conversation), None)
            .await;
        assert!(
            result.is_err(),
            "strict stay handed on to the second member"
        );
        assert_eq!(fixture.seen(), ["first"]);
    }
}

#[tokio::test]
async fn d265_named_provider_has_no_hand_on() {
    let fixture = Fixture::new();
    fixture.rest("first", Rest::Rate);
    fixture.rest("second", Rest::Rate);
    let router = fixture.router(&[
        ("first", Reply::Status(429, "too many requests")),
        ("second", Reply::Unary),
    ]);
    let result = router.dispatch(&Request::new("first/demo"), "test").await;
    assert!(result.is_err());
    assert_eq!(fixture.seen(), ["first"]);
}
