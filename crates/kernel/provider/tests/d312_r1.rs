//! Review regressions for whole-only upstreams and streamed-anyway responses.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use futures_util::StreamExt;
use hofund_codec::{Codec, OpenAiChat};
use hofund_ir::{ContentPart, Message, Request, Role, StreamEvent};
use hofund_provider::{
    Anthropic, AttemptHook, AttemptRoute, Completion, Endpoint, OpenAiCompat, OpenAiProtocol,
    Provider,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

fn request() -> Request {
    let mut request = Request::new("demo");
    let mut message = Message::new(Role::User);
    message.content.push(ContentPart::text("ping"));
    request.messages.push(message);
    request.stream = true;
    request.params.max_tokens = Some(32);
    request
}

fn chat_tool_body() -> Value {
    json!({
        "id": "chatcmpl-tool",
        "object": "chat.completion",
        "created": 1,
        "model": "demo",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "weather", "arguments": "{\"city\":\"Paris\"}"}
                }]
            },
            "finish_reason": "tool_calls"
        }]
    })
}

fn chat_reasoning_body() -> Value {
    json!({
        "id": "chatcmpl-reasoning",
        "object": "chat.completion",
        "created": 1,
        "model": "demo",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": "pong",
                "reasoning_content": "considering"
            },
            "finish_reason": "stop"
        }]
    })
}

fn messages_tool_body() -> Value {
    json!({
        "id": "msg_tool",
        "type": "message",
        "role": "assistant",
        "model": "demo",
        "content": [{
            "type": "tool_use",
            "id": "call_1",
            "name": "weather",
            "input": {"city": "Paris"}
        }],
        "stop_reason": "tool_use"
    })
}

fn messages_reasoning_body() -> Value {
    json!({
        "id": "msg_reasoning",
        "type": "message",
        "role": "assistant",
        "model": "demo",
        "content": [
            {"type": "thinking", "thinking": "considering"},
            {"type": "text", "text": "pong"}
        ],
        "stop_reason": "end_turn"
    })
}

async fn collect_raw(completion: Completion) -> Vec<u8> {
    let Completion::Raw(mut stream) = completion.peel() else {
        panic!("expected raw Chat stream");
    };
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk.expect("raw chunk"));
    }
    bytes
}

async fn chat_client_events(upstream: &str, body: Value) -> Vec<StreamEvent> {
    let server = MockServer::start().await;
    let request_path = match upstream {
        "chat" => "/v1/chat/completions",
        "messages" => "/v1/messages",
        _ => panic!("unknown upstream"),
    };
    Mock::given(method("POST"))
        .and(path(request_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(1)
        .mount(&server)
        .await;
    let mut endpoint = Endpoint::new("whole", format!("{}/v1", server.uri()));
    endpoint.stream_off = true;
    let completion = match upstream {
        "chat" => OpenAiCompat::new(OpenAiProtocol::Chat, endpoint)
            .expect("Chat adapter")
            .execute(request(), "openai-chat")
            .await
            .expect("whole Chat reply"),
        "messages" => {
            endpoint.base_url = server.uri();
            Anthropic::new(endpoint)
                .expect("Messages adapter")
                .execute(request(), "openai-chat")
                .await
                .expect("whole Messages reply")
        }
        _ => unreachable!(),
    };
    match completion.peel() {
        Completion::Raw(mut stream) => {
            let mut bytes = Vec::new();
            while let Some(chunk) = stream.next().await {
                bytes.extend_from_slice(&chunk.expect("raw chunk"));
            }
            OpenAiChat
                .decode_stream(&bytes)
                .expect("native Chat client stream")
        }
        Completion::Stream(mut stream) => {
            let mut events = Vec::new();
            while let Some(event) = stream.next().await {
                events.push(event.expect("translated event"));
            }
            let encoded = OpenAiChat
                .encode_stream(&events)
                .expect("translated Chat client stream");
            OpenAiChat
                .decode_stream(&encoded)
                .expect("decode translated Chat client stream")
        }
        Completion::Unary(_) | Completion::Produced { .. } => panic!("expected a stream"),
    }
}

fn assert_tool_call(events: &[StreamEvent]) {
    let start = events
        .iter()
        .find_map(|event| match event {
            StreamEvent::ContentBlockStart(start) => Some(start),
            _ => None,
        })
        .expect("tool block");
    assert_eq!(start.index, 2);
    assert!(matches!(
        &start.block,
        hofund_ir::BlockStart::ToolCall { id, name } if id == "call_1" && name == "weather"
    ));
    let arguments = events
        .iter()
        .find_map(|event| match event {
            StreamEvent::ToolArgumentsDelta(delta) => Some(delta),
            _ => None,
        })
        .expect("arguments");
    assert_eq!(arguments.index, 2);
    assert_eq!(arguments.partial_json, "{\"city\":\"Paris\"}");
}

fn assert_reasoning(events: &[StreamEvent]) {
    let thinking = events
        .iter()
        .find_map(|event| match event {
            StreamEvent::ThinkingDelta(delta) => Some(delta),
            _ => None,
        })
        .expect("thinking");
    assert_eq!(thinking.index, 1);
    assert_eq!(thinking.text, "considering");
    let text = events
        .iter()
        .find_map(|event| match event {
            StreamEvent::TextDelta(delta) => Some(delta),
            _ => None,
        })
        .expect("text");
    assert_eq!(text.index, 0);
    assert_eq!(text.text, "pong");
}

#[tokio::test]
async fn d312_tool_call_reply_uses_canonical_chat_indices() {
    assert_tool_call(&chat_client_events("chat", chat_tool_body()).await);
    assert_tool_call(&chat_client_events("messages", messages_tool_body()).await);
}

#[tokio::test]
async fn d312_reasoning_reply_uses_canonical_chat_indices() {
    assert_reasoning(&chat_client_events("chat", chat_reasoning_body()).await);
    assert_reasoning(&chat_client_events("messages", messages_reasoning_body()).await);
}

fn write_chunk(socket: &mut std::net::TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    write!(socket, "{:X}\r\n", bytes.len())?;
    socket.write_all(bytes)?;
    socket.write_all(b"\r\n")?;
    socket.flush()
}

fn live_sse_server() -> (
    String,
    oneshot::Receiver<()>,
    mpsc::Sender<()>,
    JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    let (written_tx, written_rx) = oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept");
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut buffer).expect("read request");
            assert_ne!(read, 0, "request ended before headers");
            request.extend_from_slice(&buffer[..read]);
        }
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .expect("headers");
        write_chunk(
            &mut socket,
            b"data: {\"id\":\"c\",\"model\":\"demo\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"pong\"}}]}\n\n",
        )
        .expect("first event");
        written_tx.send(()).expect("first event written");
        release_rx.recv().expect("client read release");
        let _ = write_chunk(
            &mut socket,
            b"data: {\"id\":\"c\",\"model\":\"demo\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        );
        let _ = socket.write_all(b"0\r\n\r\n");
    });
    (format!("http://{address}"), written_rx, release_tx, server)
}

async fn assert_first_event_arrives_before_eof(inbound: &'static str) {
    let (base, written, release, server) = live_sse_server();
    let mut endpoint = Endpoint::new("whole", format!("{base}/v1"));
    endpoint.stream_off = true;
    let provider: Arc<dyn Provider> =
        Arc::new(OpenAiCompat::new(OpenAiProtocol::Chat, endpoint).expect("Chat adapter"));
    let caller = Arc::clone(&provider);
    let mut execute = tokio::spawn(async move { caller.execute(request(), inbound).await });
    written.await.expect("upstream first event");
    let completion = match tokio::time::timeout(Duration::from_secs(2), &mut execute).await {
        Ok(result) => result
            .expect("execute task")
            .expect("streamed-anyway response"),
        Err(_) => {
            release.send(()).expect("release buffered response");
            let _ = execute.await;
            server.join().expect("server");
            panic!("first event was buffered until upstream EOF");
        }
    };
    match completion.peel() {
        Completion::Raw(mut stream) => {
            let first = stream
                .next()
                .await
                .expect("first raw chunk")
                .expect("raw chunk");
            assert!(String::from_utf8_lossy(&first).contains("pong"));
            release.send(()).expect("release remaining response");
            while let Some(chunk) = stream.next().await {
                chunk.expect("remaining raw chunk");
            }
        }
        Completion::Stream(mut stream) => {
            let first_text = loop {
                match stream.next().await {
                    Some(Ok(StreamEvent::TextDelta(delta))) => break delta,
                    Some(Ok(_)) => {}
                    Some(Err(error)) => panic!("translated stream: {error}"),
                    None => panic!("translated stream ended before text"),
                }
            };
            assert_eq!(first_text.text, "pong");
            release.send(()).expect("release remaining response");
            while let Some(event) = stream.next().await {
                event.expect("remaining translated event");
            }
        }
        Completion::Unary(_) | Completion::Produced { .. } => panic!("expected a stream"),
    }
    server.join().expect("server");
}

#[tokio::test]
async fn d312_native_streamed_anyway_delivers_before_eof() {
    assert_first_event_arrives_before_eof("openai-chat").await;
}

#[tokio::test]
async fn d312_translated_streamed_anyway_delivers_before_eof() {
    assert_first_event_arrives_before_eof("anthropic-messages").await;
}

struct RefuseOnce {
    calls: AtomicUsize,
}

impl Respond for RefuseOnce {
    fn respond(&self, _request: &MockRequest) -> ResponseTemplate {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            ResponseTemplate::new(400).set_body_json(json!({"error": {"message": "retry"}}))
        } else {
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-retry",
                "object": "chat.completion",
                "model": "demo",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "pong"},
                    "finish_reason": "stop"
                }]
            }))
        }
    }
}

struct StreamingReplacement;

impl AttemptHook for StreamingReplacement {
    fn retry(&self, _route: &AttemptRoute, _status: u16, _body: &[u8]) -> Option<Vec<u8>> {
        Some(
            serde_json::to_vec(&json!({
                "model": "demo",
                "stream": true,
                "stream_options": {"include_usage": true},
                "messages": []
            }))
            .expect("replacement"),
        )
    }
}

#[tokio::test]
async fn d312_retry_replacement_keeps_stream_off() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(RefuseOnce {
            calls: AtomicUsize::new(0),
        })
        .expect(2)
        .mount(&server)
        .await;
    let mut endpoint = Endpoint::new("whole", format!("{}/v1", server.uri()));
    endpoint.stream_off = true;
    let provider = OpenAiCompat::new(OpenAiProtocol::Chat, endpoint).expect("Chat adapter");
    let completion = provider
        .execute_with_attempt(request(), "openai-chat", Some(&StreamingReplacement))
        .await
        .expect("retry response");
    let bytes = collect_raw(completion).await;
    OpenAiChat.decode_stream(&bytes).expect("Chat stream");
    let calls = server.received_requests().await.expect("requests");
    assert_eq!(calls.len(), 2);
    for call in calls {
        let body: Value = serde_json::from_slice(&call.body).expect("request JSON");
        assert_eq!(body["stream"], json!(false));
        assert!(body.get("stream_options").is_none());
    }
}

#[tokio::test]
async fn d312_refusal_stays_a_non_streaming_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(429).set_body_json(
            json!({"error": {"message": "rate limited", "type": "rate_limit_error"}}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let mut endpoint = Endpoint::new("whole", format!("{}/v1", server.uri()));
    endpoint.stream_off = true;
    let provider = OpenAiCompat::new(OpenAiProtocol::Chat, endpoint).expect("Chat adapter");
    let error = match provider.execute(request(), "openai-chat").await {
        Err(error) => error,
        Ok(_) => panic!("429 refusal became a completion"),
    };
    assert_eq!(error.status, Some(429));
    assert!(error.to_string().contains("rate limited"));
}
