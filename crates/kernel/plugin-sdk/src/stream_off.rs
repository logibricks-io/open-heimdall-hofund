//! Whole-request shaping and reconstruction of a client's requested stream.

use hofund_codec::Codec;
use hofund_ir::{
    BlockStart, ContentBlockStart, ContentBlockStop, ContentPart, MessageDelta, MessageStart,
    MessageStop, Response, StreamEvent, TextDelta, ThinkingDelta, ToolArgumentsDelta,
};

/// Converts one whole response to canonical events for the target encoder.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn response_events(response: Response, encoder_protocol: &str) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    let initial_usage = response.usage.clone().map(|mut usage| {
        usage.output_tokens = Some(0);
        usage
    });
    events.push(StreamEvent::MessageStart(MessageStart {
        id: response.id,
        model: response.model,
        usage: initial_usage,
        extensions: response.extensions,
    }));
    let content_order = matches!(encoder_protocol, "anthropic-messages" | "bedrock-converse");
    let mut content_index = 0_u32;
    let mut tool_index = 2_u32;
    for part in response.message.content {
        if matches!(
            part,
            ContentPart::Image(_) | ContentPart::ToolResult(_) | ContentPart::Unknown(_)
        ) {
            continue;
        }
        let index = if content_order {
            let index = content_index;
            content_index = content_index.saturating_add(1);
            index
        } else {
            match &part {
                ContentPart::Text(_) => 0,
                ContentPart::Thinking(_) => 1,
                ContentPart::ToolCall(_) => {
                    let index = tool_index;
                    tool_index = tool_index.saturating_add(1);
                    index
                }
                _ => unreachable!(),
            }
        };
        let (block, extensions) = match &part {
            ContentPart::Text(part) => (BlockStart::Text, part.extensions.clone()),
            ContentPart::Thinking(part) => (
                BlockStart::Thinking {
                    redacted: part.redacted,
                    data: part.data.clone(),
                },
                part.extensions.clone(),
            ),
            ContentPart::ToolCall(part) => (
                BlockStart::ToolCall {
                    id: part.id.clone(),
                    name: part.name.clone(),
                },
                part.extensions.clone(),
            ),
            _ => unreachable!(),
        };
        events.push(StreamEvent::ContentBlockStart(ContentBlockStart {
            index,
            block,
            extensions,
        }));
        match part {
            ContentPart::Text(part) => {
                events.push(StreamEvent::TextDelta(TextDelta {
                    index,
                    text: part.text,
                    extensions: part.extensions,
                }));
            }
            ContentPart::Thinking(part) => {
                if !part.text.is_empty() {
                    events.push(StreamEvent::ThinkingDelta(ThinkingDelta {
                        index,
                        text: part.text,
                        extensions: part.extensions.clone(),
                    }));
                }
                if let Some(signature) = part.signature {
                    events.push(StreamEvent::SignatureDelta(hofund_ir::SignatureDelta {
                        index,
                        signature,
                        extensions: part.extensions,
                    }));
                }
            }
            ContentPart::ToolCall(part) => {
                events.push(StreamEvent::ToolArgumentsDelta(ToolArgumentsDelta {
                    index,
                    partial_json: part.arguments.to_text(),
                    extensions: part.extensions,
                }));
            }
            _ => unreachable!(),
        }
        events.push(StreamEvent::ContentBlockStop(ContentBlockStop {
            index,
            extensions: hofund_ir::Extensions::default(),
        }));
    }
    events.push(StreamEvent::MessageDelta(MessageDelta {
        stop: response.stop,
        usage: response.usage,
        extensions: hofund_ir::Extensions::default(),
    }));
    events.push(StreamEvent::MessageStop(MessageStop::default()));
    events
}

/// Whether bytes begin with server-sent event framing.
#[must_use]
pub fn is_stream(bytes: &[u8]) -> bool {
    let trimmed = trim_ascii(bytes);
    trimmed.starts_with(b"data:") || trimmed.starts_with(b"event:") || trimmed.starts_with(b":")
}

/// Converts a whole body to its native stream, or returns `None` if it is not
/// recognizable as a whole response or an existing event stream.
#[must_use]
pub fn whole_as_stream(codec: &dyn Codec, bytes: &[u8]) -> Option<Vec<u8>> {
    if is_stream(bytes) {
        return Some(bytes.to_vec());
    }
    let trimmed = trim_ascii(bytes);
    if codec.id() == "generative-language" {
        return generative_stream(trimmed);
    }
    let response = codec.decode_response(trimmed).ok()?;
    codec
        .encode_stream(&response_events(response, codec.id()))
        .ok()
}

fn generative_stream(bytes: &[u8]) -> Option<Vec<u8>> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let values = match value {
        serde_json::Value::Object(_) => vec![value],
        serde_json::Value::Array(values) if !values.is_empty() => values,
        _ => return None,
    };
    let mut out = Vec::new();
    for value in values {
        if !value.is_object() {
            return None;
        }
        out.extend_from_slice(b"data: ");
        serde_json::to_writer(&mut out, &value).ok()?;
        out.extend_from_slice(b"\n\n");
    }
    Some(out)
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[1..];
    }
    bytes
}

/// Forces an encoded request to ask for a whole reply.
#[must_use]
pub fn whole_request_body(codec: &dyn Codec, body: Vec<u8>) -> Vec<u8> {
    if codec.id() == "generative-language" {
        return body;
    }
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    let Some(object) = value.as_object_mut() else {
        return body;
    };
    object.insert("stream".to_owned(), serde_json::Value::Bool(false));
    if codec.id() == "openai-chat" {
        object.remove("stream_options");
    }
    serde_json::to_vec(&value).unwrap_or(body)
}
