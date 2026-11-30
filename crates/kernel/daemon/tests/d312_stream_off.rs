//! D-312: a whole-only relay serves native and translated client streams.

mod support;

use std::fs;

use hofund_daemon::start_for_test;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn d312_whole_only_relay_serves_native_and_translated_streams() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta/models/demo:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "candidates": [{
                "content": {"role": "model", "parts": [{"text": "pong"}]},
                "finishReason": "STOP",
                "index": 0
            }],
            "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 1, "totalTokenCount": 4},
            "modelVersion": "demo"
        })))
        .expect(2)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().expect("temp dir");
    let config = dir.path().join("hofund.toml");
    fs::write(
        &config,
        format!(
            "listen = \"127.0.0.1:0\"\ntoken_file = \"token\"\nusage_file = \"usage.sqlite\"\n\
             [[providers]]\nid = \"whole\"\nprotocol = \"generative-language\"\n\
             base_url = \"{}/v1beta\"\napi_key = \"test-key\"\nstream_off = true\n\
             [[routes]]\nmodel = \"demo\"\nupstreams = [\"whole\"]\n",
            server.uri()
        ),
    )
    .expect("config");
    let running = start_for_test(&config).await.expect("start");
    let token = fs::read_to_string(dir.path().join("token"))
        .expect("token")
        .trim()
        .to_owned();
    let client = support::builder().build().expect("client");
    let calls = [
        (
            "/v1beta/models/demo:streamGenerateContent?alt=sse",
            r#"{"contents":[{"role":"user","parts":[{"text":"ping"}]}]}"#,
        ),
        (
            "/v1/chat/completions",
            r#"{"model":"demo","stream":true,"messages":[{"role":"user","content":"ping"}]}"#,
        ),
    ];
    for (route, body) in calls {
        let response = client
            .post(format!("http://{}{route}", running.local_addr))
            .header("authorization", format!("Bearer {token}"))
            .body(body)
            .send()
            .await
            .expect("client call");
        assert_eq!(response.status().as_u16(), 200, "{route}");
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok()),
            Some("text/event-stream"),
            "{route}"
        );
        let text = response.text().await.expect("client stream");
        assert!(text.contains("pong"), "{route}: {text}");
    }
    let seen = server.received_requests().await.expect("upstream calls");
    assert_eq!(seen.len(), 2);
    for call in seen {
        assert_eq!(call.url.path(), "/v1beta/models/demo:generateContent");
        assert!(call.url.query().is_none());
        assert_eq!(
            call.headers
                .get("accept")
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        let body: Value = serde_json::from_slice(&call.body).expect("request json");
        assert!(body.get("stream").is_none());
    }
    support::shutdown(running).await;
}
