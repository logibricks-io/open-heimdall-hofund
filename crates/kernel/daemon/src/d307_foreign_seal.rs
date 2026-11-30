use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hofund_codec::{Codec, OpenAiResponses};
use hofund_provider::{Endpoint, OpenAiCompat, OpenAiProtocol};
use hofund_router::affinity::{Conversation, Stays};
use hofund_router::{Completion, CooldownPolicy, Cooldowns, Snapshot};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CLEAN_STREAM: &str = concat!(
    "event: response.created\n",
    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_clean\",\"model\":\"demo\"}}\n\n",
    "event: response.output_text.delta\n",
    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"clean\"}\n\n",
    "event: response.completed\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_clean\",\"status\":\"completed\",\"output\":[]}}\n\n"
);

#[derive(Clone)]
enum Refusal {
    Whole(String),
    Stream(String),
    LeadingStream(String),
}

struct Live {
    _dir: tempfile::TempDir,
    _server: MockServer,
    snapshot: Snapshot,
    seen: Arc<Mutex<Vec<Value>>>,
}

impl Live {
    fn seen(&self) -> Vec<Value> {
        self.seen.lock().expect("seen requests").clone()
    }
}

fn protocol() -> &'static str {
    concat!("open", "ai", "-responses")
}

fn message(masked: bool) -> String {
    let resource = if masked {
        "***".to_owned()
    } else {
        ["Az", "ure"].concat()
    };
    format!(
        "The requested item was created under a different {resource} {} resource. Use the same resource that created the item to access it.",
        ["Open", "AI"].concat()
    )
}

fn failed_stream(message: &str, with_created: bool) -> String {
    let created = serde_json::json!({
        "type": "response.created",
        "response": {"id": "resp_refused", "model": "demo"}
    });
    let failed = serde_json::json!({
        "type": "response.failed",
        "response": {
            "id": "resp_refused",
            "status": "failed",
            "error": {"type": "api_error", "message": message}
        }
    });
    let mut stream = String::new();
    if with_created {
        stream.push_str(&format!("event: response.created\ndata: {created}\n\n"));
    }
    stream.push_str(&format!("event: response.failed\ndata: {failed}\n\n"));
    stream
}

fn has_seal(body: &Value, seal: &str) -> bool {
    body["input"].as_array().is_some_and(|input| {
        input.iter().any(|item| {
            item["type"] == "reasoning" && item["encrypted_content"].as_str() == Some(seal)
        })
    })
}

fn input(seals: &[&str]) -> Vec<Value> {
    let mut input: Vec<Value> = seals
        .iter()
        .map(|seal| {
            json!({"type": "reasoning", "id": format!("rs_{seal}"), "summary": [], "encrypted_content": seal})
        })
        .collect();
    input.extend([
        json!({"type": "function_call", "call_id": "call_1", "name": "shell", "arguments": "{}"}),
        json!({"type": "function_call_output", "call_id": "call_1", "output": "ok"}),
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "next"}]}),
    ]);
    input
}

async fn live(refusal: Refusal) -> Live {
    let server = MockServer::start().await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&request.body).expect("request JSON");
            recorded.lock().expect("seen requests").push(body.clone());
            if !has_seal(&body, "old-seal") {
                return ResponseTemplate::new(200).set_body_raw(CLEAN_STREAM, "text/event-stream");
            }
            match refusal.clone() {
                Refusal::Whole(message) => ResponseTemplate::new(400).set_body_json(json!({
                    "error": {"message": message, "type": "invalid_request_error"}
                })),
                Refusal::Stream(message) => ResponseTemplate::new(200)
                    .set_body_raw(failed_stream(&message, true), "text/event-stream"),
                Refusal::LeadingStream(message) => ResponseTemplate::new(200)
                    .set_body_raw(failed_stream(&message, false), "text/event-stream"),
            }
        })
        .mount(&server)
        .await;
    let adapter = Arc::new(
        OpenAiCompat::new(
            OpenAiProtocol::Responses,
            Endpoint::new("primary", server.uri()),
        )
        .expect("Responses adapter"),
    );
    let built = BTreeMap::from([(
        "primary".to_owned(),
        crate::membership::BuiltProvider {
            adapter,
            protocol: protocol(),
            timeout: Duration::from_secs(60),
            plugin_id: String::new(),
            preset_id: String::new(),
            fingerprint: String::new(),
            patience: None,
            kernel: true,
            base_url: server.uri(),
            key: None,
            key_id: String::new(),
            http_profile: hofund_plugin_host::HttpProfile::direct(),
            http_limits: hofund_plugin_host::HttpLimits::default(),
            realtime_url: String::new(),
            realtime_authorization: String::new(),
            alternates: Vec::new(),
        },
    )]);
    let routes = BTreeMap::from([(
        "demo".to_owned(),
        vec![crate::membership::PlannedHop {
            provider: "primary".to_owned(),
            subscription: None,
            member_id: None,
            at_once_group: String::new(),
            at_once: 0,
            rank: 0,
            wire_model: None,
            effort_models: None,
            effort_live: None,
            max_output_tokens: None,
            catalog_output_tokens: None,
            context_window: None,
            routing: "order".to_owned(),
            sink: false,
            patience: None,
            weight: 1,
            free: false,
            stays: Stays::Auto,
            cold_after: hofund_router::affinity::CACHE_COLD,
            service_tier: String::new(),
            units: Vec::new(),
        }],
    )]);
    let dir = tempfile::tempdir().expect("temporary directory");
    let cooldowns = Arc::new(Cooldowns::new(CooldownPolicy::default()));
    let (snapshot, _) = crate::membership::open_with_table(
        &built,
        routes,
        hofund_router::FailoverPolicy::default(),
        cooldowns,
    )
    .expect("router snapshot");
    Live {
        _dir: dir,
        _server: server,
        snapshot,
        seen,
    }
}

async fn ask(live: &Live, seals: &[&str], turn: u64) -> Result<String, String> {
    let body = serde_json::to_vec(&json!({
        "model": "demo",
        "stream": true,
        "input": input(seals)
    }))
    .expect("request body");
    let request = OpenAiResponses
        .decode_request(&body)
        .map_err(|error| error.to_string())?;
    let conversation = Conversation::new("demo|thread-foreign-seal", turn, false).with_body(body);
    let routed = live
        .snapshot
        .load()
        .dispatch_with_context(&request, protocol(), Some(&conversation), None)
        .await
        .map_err(|error| error.to_string())?;
    let Completion::Raw(mut stream) = routed.completion else {
        return Err("a same-protocol reply stays raw".to_owned());
    };
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next_chunk().await {
        bytes.extend_from_slice(&chunk.map_err(|error| error.to_string())?);
    }
    String::from_utf8(bytes).map_err(|error| error.to_string())
}

fn assert_exchange_is_kept(body: &Value) {
    let input = body["input"].as_array().expect("input");
    assert!(input.iter().any(|item| item["type"] == "function_call"));
    assert!(
        input
            .iter()
            .any(|item| item["type"] == "function_call_output")
    );
    assert!(input.iter().any(|item| item["type"] == "message"));
}

#[tokio::test]
async fn d307_real_hook_recovers_whole_and_streamed_refusals() {
    for refusal in [
        Refusal::Whole(message(false)),
        Refusal::Stream(message(true)),
        Refusal::Stream(message(false)),
    ] {
        let live = live(refusal).await;
        let body = ask(&live, &["old-seal"], 1)
            .await
            .expect("refused turn recovers");
        assert!(body.contains("clean"), "{body}");
        let first = live.seen();
        assert_eq!(first.len(), 2, "one unsealed retry: {first:?}");
        assert!(has_seal(&first[0], "old-seal"));
        assert!(!has_seal(&first[1], "old-seal"));
        assert_exchange_is_kept(&first[1]);

        let body = ask(&live, &["old-seal", "new-seal"], 2)
            .await
            .expect("later turn succeeds");
        assert!(body.contains("clean"), "{body}");
        let later = live.seen();
        assert_eq!(later.len(), 3, "the later turn needs no retry: {later:?}");
        assert!(!has_seal(&later[2], "old-seal"));
        assert!(has_seal(&later[2], "new-seal"));
        assert_exchange_is_kept(&later[2]);
    }
}

#[tokio::test]
async fn d307_unrelated_failed_stream_is_not_retried() {
    let live = live(Refusal::Stream(
        "the upstream failed for an unrelated reason".to_owned(),
    ))
    .await;
    let body = ask(&live, &["old-seal"], 1)
        .await
        .expect("an unrelated failed stream keeps its reply");
    assert!(body.contains("response.failed"), "{body}");
    assert!(body.contains("unrelated reason"), "{body}");
    assert_eq!(live.seen().len(), 1);
}

#[tokio::test]
async fn d307_unrelated_leading_failure_keeps_existing_error() {
    let live = live(Refusal::LeadingStream(
        "the upstream failed for an unrelated reason".to_owned(),
    ))
    .await;
    let error = ask(&live, &["old-seal"], 1)
        .await
        .expect_err("a leading unrelated failure stays an error");
    assert!(error.contains("unrelated reason"), "{error}");
    assert_eq!(live.seen().len(), 1);
}
