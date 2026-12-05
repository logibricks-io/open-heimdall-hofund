//! Target-encoder indices and unsupported parts in reconstructed streams.

use futures_util::StreamExt;
use hofund_codec::{AnthropicMessages, Codec, OpenAiResponses};
use hofund_ir::{ContentPart, Message, Request, Role, StreamEvent};
use hofund_provider::{Anthropic, Completion, Endpoint, OpenAiCompat, OpenAiProtocol, Provider};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request() -> Request {
    let mut request = Request::new("demo");
    let mut message = Message::new(Role::User);
    message.content.push(ContentPart::text("ping"));
    request.messages.push(message);
    request.stream = true;
    request.params.max_tokens = Some(32);
    request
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

fn chat_reasoning_body() -> Value {
    json!({
        "id": "chatcmpl-reasoning",
        "object": "chat.completion",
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

fn chat_tool_body() -> Value {
    json!({
        "id": "chatcmpl-tool",
        "object": "chat.completion",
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

fn chat_unsupported_parts_body() -> Value {
    json!({
        "id": "chatcmpl-parts",
        "object": "chat.completion",
        "model": "demo",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": [
                    {
                        "type": "image_url",
                        "image_url": {"url": "https://example.invalid/image.png"}
                    },
                    {"type": "unstreamable", "value": 1}
                ],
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

async fn execute_whole(upstream: &str, inbound: &str, body: Value) -> Completion {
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
    match upstream {
        "chat" => OpenAiCompat::new(OpenAiProtocol::Chat, endpoint)
            .expect("Chat adapter")
            .execute(request(), inbound)
            .await
            .expect("whole Chat reply"),
        "messages" => {
            endpoint.base_url = server.uri();
            Anthropic::new(endpoint)
                .expect("Messages adapter")
                .execute(request(), inbound)
                .await
                .expect("whole Messages reply")
        }
        _ => unreachable!(),
    }
}

async fn messages_wire(completion: Completion) -> Vec<Value> {
    let bytes = match completion.peel() {
        Completion::Raw(mut stream) => {
            let mut bytes = Vec::new();
            while let Some(chunk) = stream.next().await {
                bytes.extend_from_slice(&chunk.expect("raw chunk"));
            }
            bytes
        }
        Completion::Stream(mut stream) => {
            let mut events = Vec::new();
            while let Some(event) = stream.next().await {
                events.push(event.expect("translated event"));
            }
            AnthropicMessages
                .encode_stream(&events)
                .expect("Messages client stream")
        }
        Completion::Unary(_) | Completion::Produced { .. } => panic!("expected a stream"),
    };
    String::from_utf8(bytes)
        .expect("UTF-8 Messages stream")
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).expect("Messages event JSON"))
        .collect()
}

fn event_indices(events: &[Value], kind: &str) -> Vec<u64> {
    events
        .iter()
        .filter(|event| event["type"] == json!(kind))
        .map(|event| event["index"].as_u64().expect("event index"))
        .collect()
}

fn start_types(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .filter(|event| event["type"] == json!("content_block_start"))
        .map(|event| {
            event["content_block"]["type"]
                .as_str()
                .expect("content block type")
        })
        .collect()
}

#[tokio::test]
async fn d312_native_messages_tool_reply_uses_content_position_zero() {
    let events =
        messages_wire(execute_whole("messages", "anthropic-messages", messages_tool_body()).await)
            .await;
    assert_eq!(event_indices(&events, "content_block_start"), [0]);
    assert_eq!(event_indices(&events, "content_block_delta"), [0]);
    assert_eq!(event_indices(&events, "content_block_stop"), [0]);
}

#[tokio::test]
async fn d312_native_messages_thinking_then_text_uses_wire_order() {
    let events = messages_wire(
        execute_whole("messages", "anthropic-messages", messages_reasoning_body()).await,
    )
    .await;
    assert_eq!(event_indices(&events, "content_block_start"), [0, 1]);
    assert_eq!(event_indices(&events, "content_block_delta"), [0, 1]);
    assert_eq!(event_indices(&events, "content_block_stop"), [0, 1]);
    assert_eq!(start_types(&events), ["thinking", "text"]);
}

#[tokio::test]
async fn d312_translated_messages_client_uses_content_order_indices() {
    let events =
        messages_wire(execute_whole("chat", "anthropic-messages", chat_reasoning_body()).await)
            .await;
    assert_eq!(event_indices(&events, "content_block_start"), [0, 1]);
    assert_eq!(event_indices(&events, "content_block_delta"), [0, 1]);
    assert_eq!(start_types(&events), ["thinking", "text"]);
}

#[tokio::test]
async fn d312_converse_tool_reply_uses_content_position_zero() {
    let completion = execute_whole("chat", "bedrock-converse", chat_tool_body()).await;
    let Completion::Stream(mut stream) = completion.peel() else {
        panic!("expected translated events");
    };
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.expect("translated event"));
    }
    let tool = events
        .iter()
        .find_map(|event| match event {
            StreamEvent::ContentBlockStart(start)
                if matches!(start.block, hofund_ir::BlockStart::ToolCall { .. }) =>
            {
                Some(start)
            }
            _ => None,
        })
        .expect("tool block");
    assert_eq!(tool.index, 0);
    hofund_codec::Converse
        .encode_stream(&events)
        .expect("Converse client stream");
}

#[tokio::test]
async fn d312_unstreamable_parts_are_skipped_without_consuming_tool_indices() {
    let completion = execute_whole("chat", "openai-responses", chat_unsupported_parts_body()).await;
    let Completion::Stream(mut stream) = completion.peel() else {
        panic!("expected translated events");
    };
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.expect("translated event"));
    }
    assert!(events.iter().all(|event| !matches!(
        event,
        StreamEvent::ContentBlockStart(start)
            if matches!(start.block, hofund_ir::BlockStart::Unknown { .. })
    )));
    let tool = events
        .iter()
        .find_map(|event| match event {
            StreamEvent::ContentBlockStart(start)
                if matches!(start.block, hofund_ir::BlockStart::ToolCall { .. }) =>
            {
                Some(start)
            }
            _ => None,
        })
        .expect("tool block");
    assert_eq!(tool.index, 2);
    OpenAiResponses
        .encode_stream(&events)
        .expect("Responses client stream without unknown blocks");
}
