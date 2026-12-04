//! Group routing `fit` asks the smallest known context window first (D-239).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hofund_ir::{ContentPart, Message, Response, Role};
use hofund_plugin_api::{MemberId, MemberKey, PluginError, PresetId};
use hofund_router::{
    Completion, CooldownPolicy, Cooldowns, FailoverPolicy, Hop, Member, Route, Router, RouterError,
    WaitHook,
};

#[derive(Clone, Copy)]
enum Script {
    Ok,
    Status(u16),
    Connect,
    Overflow,
    Quota,
    Credit,
    /// A short rate-limit pause, one second, which still passes.
    Soon(u16),
}

struct Fake {
    id: &'static str,
    member_id: MemberId,
    seen: Arc<Mutex<Vec<&'static str>>>,
    /// The last script repeats once the earlier ones have been used.
    scripts: Mutex<Vec<Script>>,
}

#[async_trait]
impl Member for Fake {
    fn id(&self) -> &MemberId {
        &self.member_id
    }

    fn route_id(&self) -> &str {
        self.id
    }

    fn protocol(&self) -> &str {
        "test"
    }

    async fn execute(
        &self,
        _request: hofund_router::Request,
        _inbound: &str,
    ) -> Result<Completion, PluginError> {
        self.seen.lock().expect("seen").push(self.id);
        match self.next_script() {
            Script::Ok => {
                let mut message = Message::new(Role::Assistant);
                message.content.push(ContentPart::text("ok"));
                Ok(Completion::Unary(Box::new(Response::new(message))))
            }
            Script::Status(status) => Err(PluginError::status_error(status, "unavailable")),
            Script::Connect => Err(PluginError::connect("dial failed")),
            Script::Overflow => Err(PluginError::status_error(
                400,
                "context_length_exceeded: prompt is too long",
            )),
            Script::Quota => Err(PluginError::quota_status(429, "quota")),
            Script::Credit => Err(PluginError::credit_status(402, "credit")),
            Script::Soon(status) => Err(PluginError::status_error(status, "unavailable")
                .with_retry_after(Duration::from_secs(1))),
        }
    }
}

impl Fake {
    fn next_script(&self) -> Script {
        let mut scripts = self.scripts.lock().expect("scripts");
        if scripts.len() > 1 {
            scripts.remove(0)
        } else {
            scripts.last().copied().unwrap_or(Script::Ok)
        }
    }
}

fn hop(id: &'static str, window: Option<u64>, seen: &Arc<Mutex<Vec<&'static str>>>) -> Hop {
    scripted(id, window, seen, Script::Ok)
}

fn scripted(
    id: &'static str,
    window: Option<u64>,
    seen: &Arc<Mutex<Vec<&'static str>>>,
    script: Script,
) -> Hop {
    sequenced(id, window, seen, vec![script])
}

fn sequenced(
    id: &'static str,
    window: Option<u64>,
    seen: &Arc<Mutex<Vec<&'static str>>>,
    scripts: Vec<Script>,
) -> Hop {
    let member = Arc::new(Fake {
        id,
        member_id: MemberId::from_preset(
            PresetId::try_from(id).expect("preset"),
            MemberKey::from_static("row"),
        ),
        seen: Arc::clone(seen),
        scripts: Mutex::new(scripts),
    });
    let mut hop = Hop::new(member);
    hop.context_window = window;
    hop
}

fn long_request(chars: usize) -> hofund_router::Request {
    let mut request = hofund_router::Request::new("demo");
    let mut message = Message::new(Role::User);
    message.content.push(ContentPart::text("x".repeat(chars)));
    request.messages.push(message);
    request
}

fn router(routing: &str, hops: Vec<Hop>) -> Router {
    Router::from_routes(
        BTreeMap::from([("demo".to_owned(), Route::new(hops).with_routing(routing))]),
        FailoverPolicy::default(),
    )
}

#[tokio::test]
async fn d239_fit_route_asks_the_smallest_known_window_first() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hops = vec![
        hop("wide", Some(1_000_000), &seen),
        hop("unknown", None, &seen),
        hop("narrow", Some(4_000), &seen),
    ];
    let fit = router("fit", hops);
    fit.dispatch(&hofund_router::Request::new("demo"), "test")
        .await
        .expect("fit dispatch");
    assert_eq!(seen.lock().expect("seen").as_slice(), ["narrow"]);

    seen.lock().expect("seen").clear();
    let hops = vec![
        hop("wide", Some(1_000_000), &seen),
        hop("unknown", None, &seen),
        hop("narrow", Some(4_000), &seen),
    ];
    let smart = router("smart", hops);
    smart
        .dispatch(&hofund_router::Request::new("demo"), "test")
        .await
        .expect("smart dispatch");
    assert_eq!(seen.lock().expect("seen").as_slice(), ["wide"]);
}

#[tokio::test]
async fn d239_fit_leaves_a_window_the_estimate_exceeds_until_last() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hops = vec![
        hop("narrow", Some(4_000), &seen),
        hop("wide", Some(1_000_000), &seen),
    ];
    let router = router("fit", hops);
    // 20_000 characters is 5_000 tokens, past the 4_000 window.
    router
        .dispatch(&long_request(20_000), "test")
        .await
        .expect("long request");
    assert_eq!(seen.lock().expect("seen").as_slice(), ["wide"]);
}

#[tokio::test]
async fn d313_fit_asks_the_too_small_member_after_5xx_outages() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hops = vec![
        scripted("narrow", Some(4_000), &seen, Script::Ok),
        scripted("wide", Some(1_000_000), &seen, Script::Status(500)),
        scripted("unknown", None, &seen, Script::Status(500)),
    ];
    let router = router("fit", hops);
    router
        .dispatch(&long_request(20_000), "test")
        .await
        .expect("the too-small member answers after both outages");
    assert_eq!(
        seen.lock().expect("seen").as_slice(),
        ["wide", "unknown", "narrow"]
    );
}

#[tokio::test]
async fn d239_fit_asks_the_too_small_member_after_allowance_failures() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hops = vec![
        scripted("narrow", Some(4_000), &seen, Script::Ok),
        scripted("mid", Some(100_000), &seen, Script::Quota),
        scripted("wide", Some(1_000_000), &seen, Script::Credit),
    ];
    let router = router("fit", hops);
    router
        .dispatch(&long_request(20_000), "test")
        .await
        .expect("the too-small member answers");
    assert_eq!(
        seen.lock().expect("seen").as_slice(),
        ["mid", "wide", "narrow"]
    );
}

#[tokio::test]
async fn d313_fit_an_earlier_outage_does_not_block_the_last_resort() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hops = vec![
        scripted("narrow", Some(4_000), &seen, Script::Ok),
        scripted("mid", Some(100_000), &seen, Script::Status(500)),
        scripted("wide", Some(1_000_000), &seen, Script::Quota),
    ];
    let router = router("fit", hops);
    router
        .dispatch(&long_request(20_000), "test")
        .await
        .expect("the too-small member answers");
    assert_eq!(
        seen.lock().expect("seen").as_slice(),
        ["mid", "wide", "narrow"]
    );
}

#[tokio::test]
async fn d313_fit_outage_passes_on_the_too_small_members_overflow() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hops = vec![
        scripted("narrow", Some(4_000), &seen, Script::Overflow),
        scripted("wide", Some(1_000_000), &seen, Script::Status(503)),
    ];
    let router = router("fit", hops);
    let error = match router.dispatch(&long_request(20_000), "test").await {
        Ok(_) => panic!("the too-small member refused the request"),
        Err(error) => error,
    };
    let RouterError::Upstream { upstream_id, error } = error else {
        panic!("upstream error");
    };
    assert_eq!(upstream_id, "narrow");
    assert_eq!(error.status(), Some(400));
    assert!(error.message().contains("context_length_exceeded"));
    assert_eq!(seen.lock().expect("seen").as_slice(), ["wide", "narrow"]);
}

#[tokio::test]
async fn d313_fit_outage_is_told_when_the_too_small_member_also_fails() {
    for own_status in [500, 401] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let hops = vec![
            scripted("narrow", Some(4_500), &seen, Script::Status(own_status)),
            scripted("wide", Some(1_000_000), &seen, Script::Status(503)),
        ];
        let router = router("fit", hops);
        let error = match router.dispatch(&long_request(20_000), "test").await {
            Ok(_) => panic!("both members failed"),
            Err(error) => error,
        };
        let RouterError::Upstream { upstream_id, error } = error else {
            panic!("upstream error");
        };
        assert_eq!(upstream_id, "wide", "fallback status {own_status}");
        assert_eq!(error.status(), Some(503), "fallback status {own_status}");
        assert_eq!(
            seen.lock().expect("seen").as_slice(),
            ["wide", "narrow"],
            "fallback status {own_status}"
        );
    }
}

#[tokio::test]
async fn d313_fit_outage_is_told_when_fallback_error_does_not_fail_over() {
    for own_status in [405, 400] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let hops = vec![
            scripted(
                "narrow",
                Some(4_500),
                &seen,
                Script::Status(own_status),
            ),
            scripted("wide", Some(1_000_000), &seen, Script::Status(503)),
        ];
        let router = router("fit", hops);
        let error = match router.dispatch(&long_request(20_000), "test").await {
            Ok(_) => panic!("both members failed"),
            Err(error) => error,
        };
        let RouterError::Upstream { upstream_id, error } = error else {
            panic!("upstream error");
        };
        assert_eq!(upstream_id, "wide", "fallback status {own_status}");
        assert_eq!(error.status(), Some(503), "fallback status {own_status}");
        assert_eq!(
            seen.lock().expect("seen").as_slice(),
            ["wide", "narrow"],
            "fallback status {own_status}"
        );
    }
}

#[tokio::test]
async fn d313_fit_allowance_is_told_when_fallback_error_does_not_fail_over() {
    for own_status in [405, 400] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let hops = vec![
            scripted(
                "narrow",
                Some(4_500),
                &seen,
                Script::Status(own_status),
            ),
            scripted("wide", Some(1_000_000), &seen, Script::Quota),
        ];
        let router = router("fit", hops);
        let error = match router.dispatch(&long_request(20_000), "test").await {
            Ok(_) => panic!("both members failed"),
            Err(error) => error,
        };
        let RouterError::Upstream { upstream_id, error } = error else {
            panic!("upstream error");
        };
        assert_eq!(upstream_id, "wide", "fallback status {own_status}");
        assert_eq!(error.status(), Some(429), "fallback status {own_status}");
        assert_eq!(
            seen.lock().expect("seen").as_slice(),
            ["wide", "narrow"],
            "fallback status {own_status}"
        );
    }
}

#[tokio::test]
async fn d313_fit_first_of_every_outage_is_told_when_the_fallback_fails() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hops = vec![
        scripted("narrow", Some(4_500), &seen, Script::Status(500)),
        scripted("first", Some(100_000), &seen, Script::Status(503)),
        scripted("second", Some(1_000_000), &seen, Script::Status(502)),
    ];
    let router = router("fit", hops);
    let error = match router.dispatch(&long_request(20_000), "test").await {
        Ok(_) => panic!("all members failed"),
        Err(error) => error,
    };
    let RouterError::Upstream { upstream_id, error } = error else {
        panic!("upstream error");
    };
    assert_eq!(upstream_id, "first");
    assert_eq!(error.status(), Some(503));
    assert_eq!(
        seen.lock().expect("seen").as_slice(),
        ["first", "second", "narrow"]
    );
}

#[tokio::test]
async fn d313_fit_outage_resort_still_infers_vague_overflows() {
    for own_status in [400, 500] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let hops = vec![
            scripted("narrow", Some(4_000), &seen, Script::Status(own_status)),
            scripted("wide", Some(1_000_000), &seen, Script::Status(503)),
        ];
        let router = router("fit", hops);
        let error = match router.dispatch(&long_request(20_000), "test").await {
            Ok(_) => panic!("both members failed"),
            Err(error) => error,
        };
        let RouterError::Upstream { upstream_id, error } = error else {
            panic!("upstream error");
        };
        assert_eq!(upstream_id, "narrow", "fallback status {own_status}");
        assert_eq!(error.status(), Some(400), "fallback status {own_status}");
        assert!(
            error
                .message()
                .contains("prompt is too long: about 5000 tokens"),
            "fallback status {own_status}: {}",
            error.message()
        );
        assert_eq!(
            seen.lock().expect("seen").as_slice(),
            ["wide", "narrow"],
            "fallback status {own_status}"
        );
    }
}

#[tokio::test]
async fn d313_fit_allowance_resort_still_infers_vague_overflows() {
    for own_status in [400, 500] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let hops = vec![
            scripted("narrow", Some(4_000), &seen, Script::Status(own_status)),
            scripted("wide", Some(1_000_000), &seen, Script::Quota),
        ];
        let router = router("fit", hops);
        let error = match router.dispatch(&long_request(20_000), "test").await {
            Ok(_) => panic!("both members failed"),
            Err(error) => error,
        };
        let RouterError::Upstream { upstream_id, error } = error else {
            panic!("upstream error");
        };
        assert_eq!(upstream_id, "narrow", "fallback status {own_status}");
        assert_eq!(error.status(), Some(400), "fallback status {own_status}");
        assert!(
            error
                .message()
                .contains("prompt is too long: about 5000 tokens"),
            "fallback status {own_status}: {}",
            error.message()
        );
        assert_eq!(
            seen.lock().expect("seen").as_slice(),
            ["wide", "narrow"],
            "fallback status {own_status}"
        );
    }
}

#[tokio::test]
async fn d313_fit_dial_failure_asks_the_too_small_member() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hops = vec![
        scripted("narrow", Some(4_000), &seen, Script::Overflow),
        scripted("wide", Some(1_000_000), &seen, Script::Connect),
    ];
    let router = router("fit", hops);
    let error = match router.dispatch(&long_request(20_000), "test").await {
        Ok(_) => panic!("the too-small member refused the request"),
        Err(error) => error,
    };
    let RouterError::Upstream { upstream_id, error } = error else {
        panic!("upstream error");
    };
    assert_eq!(upstream_id, "narrow");
    assert_eq!(error.status(), Some(400));
    assert_eq!(seen.lock().expect("seen").as_slice(), ["wide", "narrow"]);
}

#[tokio::test]
async fn d313_fit_allowance_is_told_when_the_too_small_members_key_fails() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hops = vec![
        scripted("narrow", Some(4_000), &seen, Script::Status(401)),
        scripted("wide", Some(1_000_000), &seen, Script::Quota),
    ];
    let router = router("fit", hops);
    let error = match router.dispatch(&long_request(20_000), "test").await {
        Ok(_) => panic!("both members failed"),
        Err(error) => error,
    };
    let RouterError::Upstream { upstream_id, error } = error else {
        panic!("upstream error");
    };
    assert_eq!(upstream_id, "wide");
    assert_eq!(error.status(), Some(429));
    assert_eq!(seen.lock().expect("seen").as_slice(), ["wide", "narrow"]);
}

#[tokio::test]
async fn d313_fit_an_earlier_non_outage_failure_still_blocks_the_resort() {
    for last in [Script::Quota, Script::Status(503)] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let hops = vec![
            scripted("narrow", Some(4_000), &seen, Script::Ok),
            scripted("mid", Some(100_000), &seen, Script::Status(429)),
            scripted("wide", Some(1_000_000), &seen, last),
        ];
        let router = router("fit", hops);
        assert!(
            router
                .dispatch(&long_request(20_000), "test")
                .await
                .is_err()
        );
        assert_eq!(seen.lock().expect("seen").as_slice(), ["mid", "wide"]);
    }
}

#[tokio::test]
async fn d313_fit_non_outage_failures_do_not_ask_the_too_small_member() {
    for status in [400, 401, 429] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let hops = vec![
            scripted("narrow", Some(4_000), &seen, Script::Ok),
            scripted("wide", Some(1_000_000), &seen, Script::Status(status)),
        ];
        let router = router("fit", hops);
        assert!(
            router
                .dispatch(&long_request(20_000), "test")
                .await
                .is_err()
        );
        assert_eq!(
            seen.lock().expect("seen").as_slice(),
            ["wide"],
            "status {status}"
        );
    }
}

#[tokio::test]
async fn d239_fit_asks_in_order_when_every_window_is_too_small() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hops = vec![
        scripted("larger", Some(2_000), &seen, Script::Ok),
        scripted("smaller", Some(1_000), &seen, Script::Status(401)),
    ];
    let router = router("fit", hops);
    router
        .dispatch(&long_request(20_000), "test")
        .await
        .expect("both windows are too small, so both are asked");
    assert_eq!(seen.lock().expect("seen").as_slice(), ["smaller", "larger"]);
}

struct Recording(Arc<Mutex<Vec<Duration>>>);

impl WaitHook for Recording {
    fn wait(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.0.lock().expect("waits").push(duration);
        Box::pin(std::future::ready(()))
    }
}

async fn ask_waiting(
    hops: Vec<Hop>,
    patience: Option<Duration>,
    request: &hofund_router::Request,
) -> (Result<hofund_router::Routed, RouterError>, Vec<Duration>) {
    let waits = Arc::new(Mutex::new(Vec::new()));
    let router = Router::from_routes(
        BTreeMap::from([(
            "demo".to_owned(),
            Route::new(hops).with_routing("fit").with_patience(patience),
        )]),
        FailoverPolicy::default(),
    );
    let result = router
        .dispatch_with_wait(
            request,
            "test",
            None,
            Some(Arc::new(Recording(Arc::clone(&waits)))),
        )
        .await;
    let waits = waits.lock().expect("waits").clone();
    (result, waits)
}

#[tokio::test]
async fn d239_fit_replan_then_allowance_asks_the_left_out_member() {
    let request = long_request(20_000);
    for scripts in [
        vec![Script::Status(500), Script::Quota],
        vec![Script::Soon(429), Script::Credit],
    ] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let hops = vec![
            sequenced("narrow", Some(4_000), &seen, vec![Script::Ok]),
            sequenced("wide", Some(1_000_000), &seen, scripts),
        ];
        let (result, waits) = ask_waiting(hops, Some(Duration::from_secs(60)), &request).await;
        result.expect("the left-out member answers after the replan");
        assert!(!waits.is_empty(), "the passing failure is replanned");
        assert_eq!(
            seen.lock().expect("seen").as_slice(),
            ["wide", "wide", "narrow"]
        );
    }
}

#[tokio::test]
async fn d313_fit_asks_the_left_out_member_after_a_replanned_outage() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hops = vec![
        sequenced("narrow", Some(4_000), &seen, vec![Script::Ok]),
        sequenced("wide", Some(1_000_000), &seen, vec![Script::Status(500)]),
    ];
    // Three seconds covers the first two-second pause and not the next one.
    let (result, waits) =
        ask_waiting(hops, Some(Duration::from_secs(3)), &long_request(20_000)).await;
    result.expect("the left-out member answers after the replan budget");
    assert_eq!(waits.len(), 1, "replanned once");
    assert_eq!(
        seen.lock().expect("seen").as_slice(),
        ["wide", "wide", "narrow"]
    );
}

#[tokio::test]
async fn d239_fit_a_resting_left_out_member_is_not_asked() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let resting = Arc::new(Fake {
        id: "narrow",
        member_id: MemberId::from_preset(
            PresetId::try_from("narrow").expect("preset"),
            MemberKey::from_static("row"),
        ),
        seen: Arc::clone(&seen),
        scripts: Mutex::new(vec![Script::Ok]),
    });
    let cooldowns = Arc::new(Cooldowns::new(CooldownPolicy::default()));
    cooldowns.record_failure_for_model(
        resting.id(),
        "demo",
        &PluginError::quota_status(429, "quota"),
    );
    let mut narrow = Hop::new(resting);
    narrow.context_window = Some(1_000);
    let hops = vec![
        narrow,
        sequenced("open", Some(2_000), &seen, vec![Script::Ok]),
        sequenced("wide", Some(1_000_000), &seen, vec![Script::Quota]),
    ];
    let router = router("fit", hops).with_cooldowns(cooldowns);
    router
        .dispatch(&long_request(20_000), "test")
        .await
        .expect("the left-out member that is not resting answers");
    assert_eq!(seen.lock().expect("seen").as_slice(), ["wide", "open"]);
}
