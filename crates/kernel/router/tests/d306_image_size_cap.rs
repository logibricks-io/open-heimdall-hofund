//! Image-size refusals fail over without cooling or trying sibling credentials.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use async_trait::async_trait;
use hofund_ir::{ContentPart, Message, Request, Response, Role};
use hofund_plugin_api::{Completion, MemberId, MemberKey, PluginError, PresetId};
use hofund_router::{CooldownPolicy, Cooldowns, FailoverPolicy, Member, Router};

struct Fake {
    route_id: &'static str,
    scope_provider: &'static str,
    member_id: MemberId,
    hits: Arc<AtomicUsize>,
    refusal: Option<(u16, &'static str)>,
}

#[async_trait]
impl Member for Fake {
    fn id(&self) -> &MemberId {
        &self.member_id
    }

    fn route_id(&self) -> &str {
        self.route_id
    }

    fn scope_provider(&self) -> &str {
        self.scope_provider
    }

    fn protocol(&self) -> &str {
        "test"
    }

    async fn execute(&self, _request: Request, _inbound: &str) -> Result<Completion, PluginError> {
        let hit = self.hits.fetch_add(1, Ordering::SeqCst) + 1;
        if hit == 1
            && let Some((status, message)) = self.refusal
        {
            return Err(PluginError::status_error(status, message));
        }
        let mut message = Message::new(Role::Assistant);
        message.content.push(ContentPart::text("ok"));
        Ok(Completion::Unary(Box::new(Response::new(message))))
    }
}

fn member(
    route_id: &'static str,
    id: &'static str,
    hits: &Arc<AtomicUsize>,
    refusal: Option<(u16, &'static str)>,
) -> Arc<dyn Member> {
    scoped_member(route_id, route_id, id, hits, refusal)
}

fn scoped_member(
    route_id: &'static str,
    scope_provider: &'static str,
    id: &'static str,
    hits: &Arc<AtomicUsize>,
    refusal: Option<(u16, &'static str)>,
) -> Arc<dyn Member> {
    Arc::new(Fake {
        route_id,
        scope_provider,
        member_id: MemberId::from_preset(
            PresetId::try_from(id).expect("preset"),
            MemberKey::from_static("row"),
        ),
        hits: Arc::clone(hits),
        refusal,
    })
}

#[tokio::test]
async fn d306_image_size_refusal_fails_over_without_cooling_or_sibling_retry() {
    for status in [400, 413] {
        let start = Instant::now();
        let clock = Arc::new(move || start);
        let cooldowns = Arc::new(Cooldowns::with_clock(CooldownPolicy::default(), clock));
        let first_hits = Arc::new(AtomicUsize::new(0));
        let sibling_hits = Arc::new(AtomicUsize::new(0));
        let next_hits = Arc::new(AtomicUsize::new(0));
        let message = "model rejects images larger than 1048576 bytes";
        let first = member("first", "first", &first_hits, Some((status, message)));
        let first_id = first.id().clone();
        let mut routes = BTreeMap::new();
        routes.insert(
            "demo".to_owned(),
            vec![
                first,
                member("first", "sibling", &sibling_hits, None),
                member("next", "next", &next_hits, None),
            ],
        );
        let router =
            Router::new(routes, FailoverPolicy::default()).with_cooldowns(Arc::clone(&cooldowns));

        let routed = router
            .dispatch(&Request::new("demo"), "inbound")
            .await
            .expect("next member answers");
        assert_eq!(routed.upstream_id, "next", "status {status}");
        assert_eq!(first_hits.load(Ordering::SeqCst), 1, "status {status}");
        assert_eq!(sibling_hits.load(Ordering::SeqCst), 0, "status {status}");
        assert_eq!(next_hits.load(Ordering::SeqCst), 1, "status {status}");
        assert!(
            cooldowns
                .record_failure_for_model(
                    &first_id,
                    "demo",
                    &PluginError::status_error(status, message),
                )
                .is_none(),
            "status {status} must not rest the member"
        );

        let routed = router
            .dispatch(&Request::new("demo"), "inbound")
            .await
            .expect("the same member serves a later request");
        assert_eq!(routed.upstream_id, "first", "status {status}");
        assert_eq!(first_hits.load(Ordering::SeqCst), 2, "status {status}");
        assert_eq!(sibling_hits.load(Ordering::SeqCst), 0, "status {status}");
        assert_eq!(next_hits.load(Ordering::SeqCst), 1, "status {status}");
    }
}

#[tokio::test]
async fn d306_image_size_refusal_skips_accounts_with_distinct_route_ids() {
    for status in [400, 413] {
        let first_hits = Arc::new(AtomicUsize::new(0));
        let sibling_hits = Arc::new(AtomicUsize::new(0));
        let next_hits = Arc::new(AtomicUsize::new(0));
        let message = "model rejects images larger than 1048576 bytes";
        let mut routes = BTreeMap::new();
        routes.insert(
            "demo".to_owned(),
            vec![
                scoped_member(
                    "account-one",
                    "shared-plugin",
                    "first",
                    &first_hits,
                    Some((status, message)),
                ),
                scoped_member(
                    "account-two",
                    "shared-plugin",
                    "sibling",
                    &sibling_hits,
                    None,
                ),
                scoped_member("next", "other-plugin", "next", &next_hits, None),
            ],
        );
        let router = Router::new(routes, FailoverPolicy::default());

        let routed = router
            .dispatch(&Request::new("demo"), "inbound")
            .await
            .expect("member with another provider scope answers");
        assert_eq!(routed.upstream_id, "next", "status {status}");
        assert_eq!(first_hits.load(Ordering::SeqCst), 1, "status {status}");
        assert_eq!(sibling_hits.load(Ordering::SeqCst), 0, "status {status}");
        assert_eq!(next_hits.load(Ordering::SeqCst), 1, "status {status}");
    }
}
