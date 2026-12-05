//! Whole-only upstream replies reconstructed as client streams on loopback mocks.

use std::sync::Arc;

use futures_util::StreamExt;
use hofund_codec::{AnthropicMessages, Codec, GenerativeLanguage, OpenAiChat, OpenAiResponses};
use hofund_ir::{ContentPart, Message, Request, Role, StreamEvent};
use hofund_provider::{
    Anthropic, Completion, Endpoint, Generative, OpenAiCompat, OpenAiProtocol, Provider,
};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request(stream: bool) -> Request {
    let mut request = Request::new("demo");
    let mut message = Message::new(Role::User);
    message.content.push(ContentPart::text("ping"));
    request.messages.push(message);
    request.stream = stream;
    request.params.max_tokens = Some(32);
    request
        .extensions
        .insert("stream_options", json!({"include_usage": true}));
    request
}

fn chat_body() -> Value {
    json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "created": 1,
        "model": "demo",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "pong"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4}
    })
}

fn responses_body() -> Value {
    json!({
        "id": "resp_1",
        "object": "response",
        "status": "completed",
        "model": "demo",
        "output": [{
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "pong", "annotations": []}]
        }],
        "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4}
    })
}

fn messages_body() -> Value {
    json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "demo",
        "content": [{"type": "text", "text": "pong"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 3, "output_tokens": 1}
    })
}

fn generative_body() -> Value {
    json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"text": "pong"}]},
            "finishReason": "STOP",
            "index": 0
        }],
        "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 1, "totalTokenCount": 4},
        "modelVersion": "demo"
    })
}

fn codec(id: &str) -> &'static dyn Codec {
    match id {
        "openai-chat" => &OpenAiChat,
        "openai-responses" => &OpenAiResponses,
        "anthropic-messages" => &AnthropicMessages,
        "generative-language" => &GenerativeLanguage,
        _ => panic!("unknown test codec"),
    }
}

fn event_text(events: &[StreamEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta(delta) => Some(delta.text.as_str()),
            _ => None,
        })
        .collect()
}

async fn completion_text(completion: Completion, inbound: &str) -> String {
    match completion.peel() {
        Completion::Raw(mut stream) => {
            let mut bytes = Vec::new();
            while let Some(chunk) = stream.next().await {
                bytes.extend_from_slice(&chunk.expect("raw chunk"));
            }
            event_text(&codec(inbound).decode_stream(&bytes).expect("client stream"))
        }
        Completion::Stream(mut stream) => {
            let mut events = Vec::new();
            while let Some(event) = stream.next().await {
                events.push(event.expect("stream event"));
            }
            event_text(&events)
        }
        Completion::Unary(_) | Completion::Produced { .. } => panic!("expected a stream"),
    }
}

async fn completion_bytes(completion: Completion) -> Vec<u8> {
    let Completion::Raw(mut stream) = completion.peel() else {
        panic!("expected raw bytes");
    };
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk.expect("raw chunk"));
    }
    bytes
}

#[tokio::test]
async fn d312_every_keyed_protocol_asks_whole_and_rebuilds_both_client_forms() {
    let cases = [
        (
            "openai-chat",
            "/v1/chat/completions",
            chat_body(),
            "anthropic-messages",
        ),
        (
            "openai-responses",
            "/v1/responses",
            responses_body(),
            "openai-chat",
        ),
        (
            "anthropic-messages",
            "/v1/messages",
            messages_body(),
            "openai-chat",
        ),
        (
            "generative-language",
            "/v1beta/models/demo:generateContent",
            generative_body(),
            "openai-chat",
        ),
    ];
    for (protocol, request_path, response, cross) in cases {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(request_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .expect(2)
            .mount(&server)
            .await;
        let base = format!("{}/v1", server.uri());
        let mut endpoint = Endpoint::new("whole", &base);
        endpoint.stream_off = true;
        let provider: Arc<dyn Provider> = match protocol {
            "openai-chat" => {
                Arc::new(OpenAiCompat::new(OpenAiProtocol::Chat, endpoint).expect("chat adapter"))
            }
            "openai-responses" => Arc::new(
                OpenAiCompat::new(OpenAiProtocol::Responses, endpoint).expect("responses adapter"),
            ),
            "anthropic-messages" => {
                endpoint.base_url = server.uri();
                Arc::new(Anthropic::new(endpoint).expect("messages adapter"))
            }
            "generative-language" => {
                endpoint.base_url = format!("{}/v1beta", server.uri());
                Arc::new(Generative::new(endpoint).expect("generative adapter"))
            }
            _ => unreachable!(),
        };
        for inbound in [protocol, cross] {
            let completion = provider
                .execute(request(true), inbound)
                .await
                .expect("whole upstream reply");
            assert_eq!(
                completion_text(completion, inbound).await,
                "pong",
                "{protocol} -> {inbound}"
            );
        }
        let seen = server.received_requests().await.expect("requests");
        assert_eq!(seen.len(), 2, "{protocol}");
        for call in seen {
            assert_eq!(call.url.path(), request_path, "{protocol}");
            assert!(call.url.query().is_none(), "{protocol}: alt=sse remained");
            assert_eq!(
                call.headers
                    .get("accept")
                    .expect("accept")
                    .to_str()
                    .expect("accept text"),
                "application/json",
                "{protocol}"
            );
            let body: Value = serde_json::from_slice(&call.body).expect("request json");
            if protocol == "generative-language" {
                assert!(body.get("stream").is_none());
            } else {
                assert_eq!(body["stream"], json!(false), "{protocol}: {body}");
            }
            if protocol == "openai-chat" {
                assert!(body.get("stream_options").is_none(), "{body}");
            }
        }
    }
}

#[tokio::test]
async fn d312_default_still_streams_and_unary_calls_stay_unary() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(concat!(
            "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"pong\"}}]}\n\n",
            "data: [DONE]\n\n"
        )))
        .expect(1)
        .mount(&server)
        .await;
    let provider = OpenAiCompat::new(
        OpenAiProtocol::Chat,
        Endpoint::new("plain", format!("{}/v1", server.uri())),
    )
    .expect("adapter");
    assert_eq!(
        completion_text(
            provider
                .execute(request(true), "openai-chat")
                .await
                .expect("stream"),
            "openai-chat"
        )
        .await,
        "pong"
    );
    let seen = server.received_requests().await.expect("stream request");
    let body: Value = serde_json::from_slice(&seen[0].body).expect("json");
    assert_eq!(body["stream"], json!(true));
    assert_eq!(body["stream_options"]["include_usage"], json!(true));

    let unary_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_body()))
        .expect(1)
        .mount(&unary_server)
        .await;
    let mut endpoint = Endpoint::new("whole", format!("{}/v1", unary_server.uri()));
    endpoint.stream_off = true;
    let provider = OpenAiCompat::new(OpenAiProtocol::Chat, endpoint).expect("adapter");
    let bytes = completion_bytes(
        provider
            .execute(request(false), "openai-chat")
            .await
            .expect("unary"),
    )
    .await;
    let body: Value = serde_json::from_slice(&bytes).expect("unary json");
    assert_eq!(body["choices"][0]["message"]["content"], json!("pong"));
}

#[tokio::test]
async fn d312_native_and_translated_generative_array_error_is_classified() {
    let element =
        json!({"error": {"code": 503, "message": "unavailable", "status": "UNAVAILABLE"}});
    let expected = hofund_plugin_sdk::transport::carried_error(
        &serde_json::to_vec(&element).expect("element JSON"),
        false,
    )
    .expect("element error")
    .status();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta/models/demo:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([element])))
        .expect(2)
        .mount(&server)
        .await;
    let mut endpoint = Endpoint::new("whole", format!("{}/v1beta", server.uri()));
    endpoint.stream_off = true;
    let provider = Generative::new(endpoint).expect("Generative adapter");
    let native = provider.execute(request(true), "generative-language").await;
    let translated = provider.execute(request(true), "openai-chat").await;
    let Err(native_error) = native else {
        panic!("array error became a native stream");
    };
    let Err(translated_error) = translated else {
        panic!("array error became a translated stream");
    };
    assert_eq!(native_error.status, expected);
    assert_eq!(translated_error.status, expected);
}

#[tokio::test]
async fn d312_native_unlabelled_event_body_uses_failure_peek() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "data: {\"error\":{\"message\":\"upstream failed\",\"type\":\"server_error\"}}\n\n",
            "application/json",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let mut endpoint = Endpoint::new("whole", format!("{}/v1", server.uri()));
    endpoint.stream_off = true;
    let provider = OpenAiCompat::new(OpenAiProtocol::Chat, endpoint).expect("Chat adapter");
    let Err(error) = provider.execute(request(true), "openai-chat").await else {
        panic!("event error became a successful stream");
    };
    assert_eq!(error.status, Some(502));
}

#[tokio::test]
async fn d312_native_whole_error_envelopes_fail_before_reconstruction() {
    let cases = [
        (
            "generative-language",
            "/v1beta/models/demo:generateContent",
            json!({"error": {"code": 503, "message": "unavailable", "status": "UNAVAILABLE"}}),
        ),
        (
            "anthropic-messages",
            "/v1/messages",
            json!({
                "id": "msg",
                "type": "message",
                "role": "assistant",
                "model": "demo",
                "content": [],
                "error": {"message": "invalid request", "type": "invalid_request_error"}
            }),
        ),
        (
            "openai-responses",
            "/v1/responses",
            json!({
                "id": "resp",
                "object": "response",
                "status": "failed",
                "model": "demo",
                "output": [],
                "error": {"code": "server_error", "message": "upstream failed"}
            }),
        ),
        (
            "openai-chat",
            "/v1/chat/completions",
            json!({
                "id": "chatcmpl",
                "object": "chat.completion",
                "model": "demo",
                "choices": [],
                "error": {"message": "upstream failed", "type": "server_error"}
            }),
        ),
    ];
    for (protocol, request_path, body) in cases {
        let bytes = serde_json::to_vec(&body).expect("error JSON");
        let expected = hofund_plugin_sdk::transport::carried_error(&bytes, false)
            .expect("carried error")
            .status();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(request_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        let mut endpoint = Endpoint::new("whole", format!("{}/v1", server.uri()));
        endpoint.stream_off = true;
        let provider: Arc<dyn Provider> = match protocol {
            "openai-chat" => {
                Arc::new(OpenAiCompat::new(OpenAiProtocol::Chat, endpoint).expect("Chat adapter"))
            }
            "openai-responses" => Arc::new(
                OpenAiCompat::new(OpenAiProtocol::Responses, endpoint).expect("Responses adapter"),
            ),
            "anthropic-messages" => {
                endpoint.base_url = server.uri();
                Arc::new(Anthropic::new(endpoint).expect("Messages adapter"))
            }
            "generative-language" => {
                endpoint.base_url = format!("{}/v1beta", server.uri());
                Arc::new(Generative::new(endpoint).expect("Generative adapter"))
            }
            _ => unreachable!(),
        };
        let error = match provider.execute(request(true), protocol).await {
            Err(error) => error,
            Ok(_) => panic!("{protocol} error envelope became a stream"),
        };
        assert_eq!(error.status, expected, "{protocol}");
    }
}

#[tokio::test]
async fn d312_non_api_success_is_refused_and_already_streamed_body_passes_through() {
    for (content_type, body) in [
        ("text/html", "<html>not a reply</html>"),
        ("application/json", ""),
        ("application/json", "this is not JSON"),
    ] {
        assert!(
            hofund_plugin_sdk::transport::not_an_api_reply(200, content_type, "", body.as_bytes())
                .is_some()
        );
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, content_type))
            .expect(1)
            .mount(&server)
            .await;
        let mut endpoint = Endpoint::new("whole", format!("{}/v1", server.uri()));
        endpoint.stream_off = true;
        let provider = OpenAiCompat::new(OpenAiProtocol::Chat, endpoint).expect("adapter");
        let error = match provider.execute(request(true), "openai-chat").await {
            Err(error) => error,
            Ok(_) => panic!("non-API success became a completion: {content_type} {body:?}"),
        };
        assert_eq!(error.status, Some(502));
    }

    let body = "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"pong\"}}]}\n\ndata: [DONE]\n\n";
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .expect(1)
        .mount(&server)
        .await;
    let mut endpoint = Endpoint::new("whole", format!("{}/v1", server.uri()));
    endpoint.stream_off = true;
    let provider = OpenAiCompat::new(OpenAiProtocol::Chat, endpoint).expect("adapter");
    let bytes = completion_bytes(
        provider
            .execute(request(true), "openai-chat")
            .await
            .expect("event stream"),
    )
    .await;
    assert_eq!(bytes, body.as_bytes());
}

#[tokio::test]
async fn d312_streamed_anyway_uses_normal_cross_protocol_translation() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "data: {\"id\":\"c\",\"model\":\"demo\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"pong\"}}]}\n\n",
                    "data: {\"id\":\"c\",\"model\":\"demo\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                )),
        )
        .expect(1)
        .mount(&server)
        .await;
    let mut endpoint = Endpoint::new("whole", format!("{}/v1", server.uri()));
    endpoint.stream_off = true;
    let provider = OpenAiCompat::new(OpenAiProtocol::Chat, endpoint).expect("adapter");
    let completion = provider
        .execute(request(true), "anthropic-messages")
        .await
        .expect("streamed anyway");
    assert_eq!(
        completion_text(completion, "anthropic-messages").await,
        "pong"
    );
    let seen = server.received_requests().await.expect("request");
    let body: Value = serde_json::from_slice(&seen[0].body).expect("json");
    assert_eq!(body["stream"], json!(false));
}

#[tokio::test]
async fn d312_generative_array_becomes_one_data_event_per_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta/models/demo:generateContent"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([generative_body(), generative_body()])),
        )
        .expect(1)
        .mount(&server)
        .await;
    let mut endpoint = Endpoint::new("whole", format!("{}/v1beta", server.uri()));
    endpoint.stream_off = true;
    let provider = Generative::new(endpoint).expect("adapter");
    let bytes = completion_bytes(
        provider
            .execute(request(true), "generative-language")
            .await
            .expect("array reply"),
    )
    .await;
    let text = String::from_utf8(bytes).expect("sse");
    assert_eq!(text.matches("data: ").count(), 2, "{text}");
    assert!(!text.contains("data: ["), "{text}");
}
