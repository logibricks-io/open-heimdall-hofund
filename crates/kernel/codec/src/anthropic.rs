//! Anthropic Messages codec.
//!
//! The leading run of system and developer messages is hoisted into the
//! top-level system channel. A Messages client may keep a later system
//! message in `messages`. A translated request folds a system or developer
//! message that follows a reply into a user `<system-reminder>`. This codec
//! never writes `role: "developer"` inside `messages`. Tool results stay on
//! user messages. See `docs/codecs.md` for the field mapping and the
//! conversions that drop data.

use std::collections::BTreeSet;

use hofund_ir::{
    BlockStart, ContentBlockStart, ContentBlockStop, ContentPart, Effort, Extensions,
    GenerationParams, ImagePart, ImageSource, Message, MessageDelta, MessageStart, MessageStop,
    Ping, Request, Response, Role, SignatureDelta, Stop, StopReason, StreamEvent, TextDelta,
    TextPart, ThinkingDelta, ThinkingPart, Tool, ToolArguments, ToolArgumentsDelta, ToolCallPart,
    ToolChoice, ToolChoiceMode, ToolResultPart, UnknownEvent, UnknownPart, Usage,
};
use serde_json::Value;

use crate::error::CodecError;
use crate::jsonutil::{
    Object, combine_extensions, expect_array, expect_object, insert_f64, insert_u64, parse_object,
    require_index, require_string, take_bool, take_f64, take_object, take_string, take_string_list,
    take_u64, to_bytes,
};
use crate::sse::{self, SseFrame, SseParser};
use crate::{Codec, StreamDecoder, StreamEncoder};

/// Codec for the Anthropic Messages protocol.
#[derive(Debug, Default, Clone, Copy)]
pub struct AnthropicMessages;

impl Codec for AnthropicMessages {
    fn id(&self) -> &'static str {
        "anthropic-messages"
    }

    fn decode_request(&self, bytes: &[u8]) -> Result<Request, CodecError> {
        decode_request(bytes)
    }

    fn encode_request(&self, request: &Request) -> Result<Vec<u8>, CodecError> {
        encode_request(request)
    }

    fn decode_response(&self, bytes: &[u8]) -> Result<Response, CodecError> {
        decode_response(bytes)
    }

    fn encode_response(&self, response: &Response) -> Result<Vec<u8>, CodecError> {
        encode_response(response)
    }

    fn encode_stream(&self, events: &[StreamEvent]) -> Result<Vec<u8>, CodecError> {
        encode_stream(events)
    }

    fn stream_end(&self) -> crate::StreamEnd {
        crate::StreamEnd::Named
    }

    fn stream_decoder(&self) -> Box<dyn StreamDecoder> {
        Box::new(Decoder::default())
    }

    fn stream_encoder(&self) -> Box<dyn crate::StreamEncoder> {
        Box::new(Encoder::default())
    }

    fn encode_error(&self, status: u16, message: &str) -> Vec<u8> {
        encode_error(status, message)
    }

    fn model_paths(&self) -> &'static [&'static [&'static str]] {
        &[&["model"], &["message", "model"]]
    }
}

#[derive(Debug, Default)]
struct Decoder {
    parser: SseParser,
}

impl StreamDecoder for Decoder {
    fn push(&mut self, chunk: &[u8]) -> Result<Vec<StreamEvent>, CodecError> {
        let frames = self.parser.push(chunk)?;
        frames_to_events(frames)
    }

    fn finish(&mut self) -> Result<Vec<StreamEvent>, CodecError> {
        let frames = self.parser.finish()?;
        frames_to_events(frames)
    }
}

fn frames_to_events(frames: Vec<SseFrame>) -> Result<Vec<StreamEvent>, CodecError> {
    let mut events = Vec::new();
    for frame in frames {
        events.extend(decode_frame(frame)?);
    }
    Ok(events)
}

fn decode_request(bytes: &[u8]) -> Result<Request, CodecError> {
    let mut object = parse_object(bytes)?;
    let model = require_string(&mut object, "model")?;
    let mut messages = Vec::new();
    if let Some(system) = object.remove("system")
        && !system.is_null()
    {
        messages.push(Message {
            role: Role::System,
            content: decode_body(system, "system")?,
            extensions: Extensions::new(),
        });
    }
    let raw_messages = match object.remove("messages") {
        Some(value) => expect_array(value, "messages")?,
        None => return Err(CodecError::MissingField("messages")),
    };
    for message in raw_messages {
        messages.push(decode_message(message)?);
    }
    let tools = decode_tools(object.remove("tools"))?;
    let tool_choice = match object.remove("tool_choice") {
        Some(value) if !value.is_null() => Some(decode_tool_choice(value)?),
        _ => None,
    };
    if tools.is_empty()
        && tool_choice
            .as_ref()
            .is_some_and(|choice| choice.mode == ToolChoiceMode::Required)
    {
        return Err(CodecError::Unsupported {
            message: "tool_choice `any` requires at least one tool".to_owned(),
        });
    }
    let params = GenerationParams {
        max_tokens: take_u64(&mut object, "max_tokens")?,
        temperature: take_f64(&mut object, "temperature")?,
        top_p: take_f64(&mut object, "top_p")?,
        top_k: take_u64(&mut object, "top_k")?,
        stop: take_string_list(&mut object, "stop_sequences")?,
        effort: messages_effort(&object),
        ..GenerationParams::default()
    };
    let stream = take_bool(&mut object, "stream")?.unwrap_or(false);
    let mut request = Request::new(model)
        .with_messages(messages)
        .with_tools(tools)
        .with_tool_choice(tool_choice)
        .with_params(params)
        .with_stream(stream)
        .with_extensions(Extensions::from_map(object));
    if invalid_cache_marks(&request) {
        strip_cache_marks(&mut request);
    }
    unsign_calls(&mut request);
    request.extensions.insert(MESSAGES_WIRE, Value::Bool(true));
    Ok(request)
}

fn invalid_cache_marks(request: &Request) -> bool {
    let mut five_minutes = false;
    for message in &request.messages {
        for part in &message.content {
            if invalid_part_cache(part, &mut five_minutes) {
                return true;
            }
        }
    }
    for tool in &request.tools {
        if invalid_mark(&tool.extensions, &mut five_minutes) {
            return true;
        }
    }
    false
}

fn invalid_part_cache(part: &ContentPart, five_minutes: &mut bool) -> bool {
    if invalid_mark(part_extensions(part), five_minutes) {
        return true;
    }
    match part {
        ContentPart::ToolResult(part) => part
            .content
            .iter()
            .any(|child| invalid_part_cache(child, five_minutes)),
        _ => false,
    }
}

fn invalid_mark(extensions: &Extensions, five_minutes: &mut bool) -> bool {
    let Some(mark) = extensions.get("cache_control") else {
        return false;
    };
    let ttl = mark.get("ttl").and_then(Value::as_str).unwrap_or("5m");
    if *five_minutes && ttl == "1h" {
        return true;
    }
    *five_minutes |= ttl == "5m";
    false
}

fn strip_cache_marks(request: &mut Request) {
    for message in &mut request.messages {
        message.extensions.remove("cache_control");
        for part in &mut message.content {
            strip_part_cache(part);
        }
    }
    for tool in &mut request.tools {
        tool.extensions.remove("cache_control");
    }
}

fn strip_part_cache(part: &mut ContentPart) {
    match part {
        ContentPart::Text(part) => part.extensions.remove("cache_control"),
        ContentPart::Image(part) => part.extensions.remove("cache_control"),
        ContentPart::ToolCall(part) => part.extensions.remove("cache_control"),
        ContentPart::ToolResult(part) => {
            part.extensions.remove("cache_control");
            for child in &mut part.content {
                strip_part_cache(child);
            }
            None
        }
        ContentPart::Thinking(part) => part.extensions.remove("cache_control"),
        ContentPart::Unknown(part) => part.extensions.remove("cache_control"),
    };
}

fn part_extensions(part: &ContentPart) -> &Extensions {
    match part {
        ContentPart::Text(part) => &part.extensions,
        ContentPart::Image(part) => &part.extensions,
        ContentPart::ToolCall(part) => &part.extensions,
        ContentPart::ToolResult(part) => &part.extensions,
        ContentPart::Thinking(part) => &part.extensions,
        ContentPart::Unknown(part) => &part.extensions,
    }
}

fn unsign_calls(request: &mut Request) {
    for message in &mut request.messages {
        for part in &mut message.content {
            let id = match part {
                ContentPart::ToolCall(part) => &mut part.id,
                ContentPart::ToolResult(part) => &mut part.id,
                _ => continue,
            };
            if let Some(unsigned) = unsigned_id(id) {
                *id = unsigned.to_owned();
            }
        }
    }
}

fn unsigned_id(id: &str) -> Option<&str> {
    // A mark never starts the id: the search begins after its first character.
    let mut offset = id.chars().next().map_or(0, char::len_utf8);
    while let Some(found) = id[offset..].find("__ts") {
        let at = offset + found;
        let mut rest = &id[at + "__ts".len()..];
        offset = at + 1;
        let raw = rest.starts_with('r');
        if raw {
            rest = &rest[1..];
        }
        let kept = !raw && rest.starts_with('k');
        if kept {
            rest = &rest[1..];
        }
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let Some(signature) = rest[digits..].strip_prefix("__") else {
            continue;
        };
        if kept && digits == 0 {
            // A kept signature's mark always carries its length.
            continue;
        }
        // The first mark decides: a signature cut short is none.
        if digits > 0 && rest[..digits] != signature.len().to_string() {
            return None;
        }
        if kept {
            // A kept signature points into a store this gateway does not
            // hold, so it reads as no signature and the id stays whole.
            return None;
        }
        if signature.is_empty()
            || !signature
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return None;
        }
        return Some(&id[..at]);
    }
    None
}

/// Set on decode so encode can tell a Messages client from a translation.
///
/// Cross-protocol encode strips extension bags first, which drops this mark.
/// A request built without decoding Messages does not have it.
const MESSAGES_WIRE: &str = "hofund_messages_wire";

/// Set when a message object had no `content` field.
///
/// Encode omits `content` again. An explicit empty array is a different
/// shape and is written back.
const CONTENT_ABSENT: &str = "hofund_messages_content_absent";

/// Cap used when the client, the route, and the quirk profile all omit one.
///
/// Messages requires `max_tokens`. This is the unknown-model fallback from
/// `internal/gateway/maxoutput.go` (`defaultMaxTokens`), checked 2026-10-25.
/// A configured `max_output_tokens` or the `messages-default` quirk wins first.
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 16_384;

fn encode_request(request: &Request) -> Result<Vec<u8>, CodecError> {
    let max_tokens = request
        .params
        .max_tokens
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    let messages_form = request.extensions.get(MESSAGES_WIRE).is_some();
    let messages = arrange_messages(&request.messages, messages_form);
    let mut object = Object::new();
    object.insert("model".to_owned(), Value::String(request.model.clone()));
    object.insert("max_tokens".to_owned(), Value::from(max_tokens));
    if let Some(system) = encode_system(&messages)? {
        object.insert("system".to_owned(), system);
    }
    object.insert(
        "messages".to_owned(),
        Value::Array(encode_messages(&messages)?),
    );
    if !request.tools.is_empty() {
        object.insert(
            "tools".to_owned(),
            Value::Array(encode_tools(&request.tools)?),
        );
    }
    if let Some(choice) = &request.tool_choice {
        object.insert("tool_choice".to_owned(), encode_tool_choice(choice));
    }
    insert_f64(&mut object, "temperature", request.params.temperature)?;
    insert_f64(&mut object, "top_p", request.params.top_p)?;
    insert_u64(&mut object, "top_k", request.params.top_k);
    if !request.params.stop.is_empty() {
        object.insert(
            "stop_sequences".to_owned(),
            Value::Array(
                request
                    .params
                    .stop
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
    }
    if request.stream {
        object.insert("stream".to_owned(), Value::Bool(true));
    }
    write_messages_effort(&mut object, request);
    merge_kept(&request.extensions, &mut object);
    request.params.extensions.merge_into(&mut object);
    let bytes = to_bytes(&Value::Object(object))?;
    Ok(crate::messages_tools::pair_messages_tool_blocks(&bytes))
}

fn messages_effort(object: &Object) -> Option<Effort> {
    let thinking = object.get("thinking").and_then(Value::as_object);
    let kind = thinking
        .and_then(|thinking| thinking.get("type"))
        .and_then(Value::as_str);
    // A level is read only after the caller asked to think. A missing body,
    // `disabled`, `between_tools`, or any other type leaves effort unset even
    // when `output_config.effort` names one. The objects stay in the
    // extension bag, so encode writes them back unchanged.
    if !matches!(kind, Some("enabled" | "adaptive")) {
        return None;
    }
    if let Some(label) = object
        .get("output_config")
        .and_then(Value::as_object)
        .and_then(|config| config.get("effort"))
        .and_then(Value::as_str)
        && let Some(effort) = messages_config_effort(label)
    {
        return Some(effort);
    }
    let budget = thinking
        .and_then(|thinking| thinking.get("budget_tokens"))
        .and_then(json_i64)
        .unwrap_or(0);
    effort_of_budget(budget)
}

/// `output_config.effort` once thinking is enabled or adaptive.
///
/// `none` and `minimal` select low. An unknown word is not a level, so the
/// budget is used instead. Chat `reasoning_effort` is not read here.
fn messages_config_effort(label: &str) -> Option<Effort> {
    match label.trim().to_ascii_lowercase().as_str() {
        "none" | "minimal" => Some(Effort::Low),
        other => Effort::from_label(other),
    }
}

fn json_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|number| i64::try_from(number).ok()))
}

/// Maps a Messages thinking budget to a level.
///
/// The cuts are 4096, 12000, and 24000. Zero or a missing budget does not
/// request a level. A negative budget is not a level either.
fn effort_of_budget(budget: i64) -> Option<Effort> {
    match budget {
        ..=0 => None,
        1..=4096 => Some(Effort::Low),
        4097..=12000 => Some(Effort::Medium),
        12001..=24000 => Some(Effort::High),
        _ => Some(Effort::Xhigh),
    }
}

fn write_messages_effort(object: &mut Object, request: &Request) {
    let Some(effort) = request.params.effort else {
        return;
    };
    if request.extensions.get("output_config").is_some()
        || request.extensions.get("thinking").is_some()
    {
        return;
    }
    if effort == Effort::None {
        object.insert(
            "thinking".to_owned(),
            serde_json::json!({"type": "disabled"}),
        );
        return;
    }
    object.insert(
        "output_config".to_owned(),
        serde_json::json!({"effort": effort.messages_label()}),
    );
}

fn decode_response(bytes: &[u8]) -> Result<Response, CodecError> {
    let mut object = parse_object(bytes)?;
    let _ = object.remove("type");
    let _ = object.remove("role");
    let id = take_string(&mut object, "id")?;
    let model = take_string(&mut object, "model")?;
    let content = match object.remove("content") {
        Some(value) => decode_body(value, "content")?,
        None => Vec::new(),
    };
    let stop_reason = take_string(&mut object, "stop_reason")?;
    let stop_sequence = take_string(&mut object, "stop_sequence")?;
    let stop = stop_reason.map(|reason| Stop {
        reason: decode_stop_reason(&reason),
        sequence: nonempty(stop_sequence),
    });
    let usage = match take_object(&mut object, "usage")? {
        Some(usage) => Some(decode_usage(usage)?),
        None => None,
    };
    Ok(Response::new(Message {
        role: Role::Assistant,
        content,
        extensions: Extensions::new(),
    })
    .with_id(id)
    .with_model(model)
    .with_stop(stop)
    .with_usage(usage)
    .with_extensions(Extensions::from_map(object)))
}

fn encode_response(response: &Response) -> Result<Vec<u8>, CodecError> {
    if response.message.role != Role::Assistant {
        return Err(CodecError::Unsupported {
            message: "Messages responses are assistant turns".to_owned(),
        });
    }
    let mut object = Object::new();
    object.insert(
        "id".to_owned(),
        Value::String(anthropic_message_id(response.id.as_deref())),
    );
    object.insert("type".to_owned(), Value::String("message".to_owned()));
    object.insert("role".to_owned(), Value::String("assistant".to_owned()));
    if let Some(model) = &response.model {
        object.insert("model".to_owned(), Value::String(model.clone()));
    }
    object.insert(
        "content".to_owned(),
        Value::Array(encode_parts(&response.message.content)?),
    );
    if let Some(stop) = &response.stop {
        object.insert(
            "stop_reason".to_owned(),
            Value::String(encode_stop_reason(&stop.reason).to_owned()),
        );
        object.insert(
            "stop_sequence".to_owned(),
            stop.sequence.clone().map_or(Value::Null, Value::String),
        );
    }
    if let Some(usage) = &response.usage {
        object.insert("usage".to_owned(), encode_usage(usage));
    }
    response.extensions.merge_into(&mut object);
    to_bytes(&Value::Object(object))
}

fn decode_message(value: Value) -> Result<Message, CodecError> {
    let mut object = expect_object(value, "messages")?;
    let role = match require_string(&mut object, "role")?.as_str() {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "system" => Role::System,
        "developer" => Role::Developer,
        other => return Err(CodecError::UnknownRole(other.to_owned())),
    };
    let had_content = object.contains_key("content");
    let content = match object.remove("content") {
        Some(value) => decode_body(value, "content")?,
        None => Vec::new(),
    };
    let mut extensions = Extensions::from_map(object);
    if !had_content {
        extensions.insert(CONTENT_ABSENT, Value::Bool(true));
    }
    Ok(Message {
        role,
        content,
        extensions,
    })
}

/// How many leading messages belong in the top-level system channel.
fn leading_channel(messages: &[Message]) -> usize {
    messages
        .iter()
        .take_while(|message| matches!(message.role, Role::System | Role::Developer))
        .count()
}

/// Places system and developer messages where a Messages upstream can accept them.
///
/// A Messages client keeps a later system message in `messages`, and keeps
/// consecutive user and assistant messages apart so each keeps its members.
/// A folded developer reminder joins only an adjacent tool-result user.
/// Any other request follows the reference's `responseInstructions` and
/// `mergeTurns`: text before a reply joins the system channel, and text after
/// a reply becomes a user `<system-reminder>`. `developer` is never left for
/// `encode_messages` to write as that role.
fn arrange_messages(messages: &[Message], messages_form: bool) -> Vec<Message> {
    if messages_form {
        arrange_messages_client(messages)
    } else {
        arrange_translated(messages)
    }
}

fn arrange_messages_client(messages: &[Message]) -> Vec<Message> {
    let lead = leading_channel(messages);
    let mut out = messages[..lead].to_vec();
    let mut pending = Vec::new();
    for message in &messages[lead..] {
        if message.role == Role::Developer {
            let folded = fold_developer(message);
            if folded.role == Role::User {
                if pending.is_empty() && attach_reminder(&mut out, &folded) {
                    continue;
                }
                pending.push(folded);
            } else {
                out.append(&mut pending);
                out.push(folded);
            }
            continue;
        }
        if is_tool_result_user(message) && !pending.is_empty() {
            out.push(prepend_reminders(message, &pending));
            pending.clear();
            continue;
        }
        out.append(&mut pending);
        out.push(message.clone());
    }
    out.extend(pending);
    out
}

fn arrange_translated(messages: &[Message]) -> Vec<Message> {
    let mut system = Vec::new();
    let mut rest = Vec::new();
    let mut replied = false;
    for message in messages {
        if sets_replied(message) {
            replied = true;
        }
        if matches!(message.role, Role::System | Role::Developer) {
            if replied {
                let text = joined_text(message);
                if !text.is_empty() {
                    rest.push(reminder_user(&text));
                }
            } else {
                system.push(message.clone());
            }
            continue;
        }
        rest.push(message.clone());
    }
    system.extend(merge_turns(rest));
    system
}

fn fold_developer(message: &Message) -> Message {
    let text = joined_parts(message, "\n");
    if text.is_empty() {
        let mut kept = message.clone();
        kept.role = Role::System;
        return kept;
    }
    let mut reminder = reminder_user(&text);
    reminder.extensions = message.extensions.clone();
    reminder
}

fn is_tool_result_user(message: &Message) -> bool {
    message.role == Role::User
        && message
            .content
            .iter()
            .any(|part| matches!(part, ContentPart::ToolResult(_)))
}

/// Appends a folded reminder to the previous tool-result user.
fn attach_reminder(out: &mut [Message], reminder: &Message) -> bool {
    let Some(last) = out.last_mut() else {
        return false;
    };
    if !is_tool_result_user(last) {
        return false;
    }
    last.content.extend(reminder.content.clone());
    last.extensions.absorb(&reminder.extensions);
    true
}

/// Puts folded reminders in front of a tool-result user's own blocks.
///
/// The tool-result message keeps its members. Reminder members fill only the
/// keys that message does not already have.
fn prepend_reminders(tool_user: &Message, reminders: &[Message]) -> Message {
    let mut combined = tool_user.clone();
    let mut content = Vec::new();
    for reminder in reminders {
        content.extend(reminder.content.clone());
        combined.extensions.absorb(&reminder.extensions);
    }
    content.append(&mut combined.content);
    combined.content = content;
    combined
}

fn sets_replied(message: &Message) -> bool {
    message.role == Role::Assistant
        || message.content.iter().any(|part| {
            matches!(
                part,
                ContentPart::ToolCall(_) | ContentPart::ToolResult(_) | ContentPart::Thinking(_)
            )
        })
}

fn joined_text(message: &Message) -> String {
    joined_parts(message, "")
}

fn joined_parts(message: &Message, separator: &str) -> String {
    let mut text = String::new();
    let mut started = false;
    for part in &message.content {
        if let ContentPart::Text(part) = part {
            if started {
                text.push_str(separator);
            }
            started = true;
            text.push_str(&part.text);
        }
    }
    text
}

fn reminder_user(text: &str) -> Message {
    let mut message = Message::new(Role::User);
    message.content.push(ContentPart::text(format!(
        "<system-reminder>\n{text}\n</system-reminder>"
    )));
    message
}

/// Joins consecutive user or assistant turns on a translated request.
///
/// Consecutive tool-result turns are joined with each other first, and that
/// whole run is then joined with an adjacent user turn, so a following user
/// or folded reminder does not leave an earlier result in its own message.
/// A Messages client does not use this pass.
fn merge_turns(messages: Vec<Message>) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::new();
    for message in messages {
        if let Some(last) = out.last_mut() {
            let assistant = last.role == Role::Assistant && message.role == Role::Assistant;
            let users = last.role == Role::User && message.role == Role::User;
            let tools = last.role == Role::Tool && message.role == Role::Tool;
            let user_tool = (last.role == Role::User && message.role == Role::Tool)
                || (last.role == Role::Tool && message.role == Role::User);
            if assistant || users || tools || user_tool {
                if user_tool {
                    last.role = Role::User;
                }
                last.content.extend(message.content);
                last.extensions.absorb(&message.extensions);
                continue;
            }
        }
        out.push(message);
    }
    out
}

fn kept_empty(extensions: &Extensions) -> bool {
    extensions
        .iter()
        .all(|(key, _)| key == MESSAGES_WIRE || key == CONTENT_ABSENT)
}

fn merge_kept(extensions: &Extensions, object: &mut Object) {
    if extensions.get(MESSAGES_WIRE).is_none() && extensions.get(CONTENT_ABSENT).is_none() {
        extensions.merge_into(object);
        return;
    }
    let mut kept = extensions.clone();
    kept.remove(MESSAGES_WIRE);
    kept.remove(CONTENT_ABSENT);
    kept.merge_into(object);
}

fn encode_system(messages: &[Message]) -> Result<Option<Value>, CodecError> {
    let system: Vec<&Message> = messages[..leading_channel(messages)].iter().collect();
    if system.is_empty() {
        return Ok(None);
    }
    if system.len() == 1
        && kept_empty(&system[0].extensions)
        && system[0].content.len() == 1
        && matches!(&system[0].content[0], ContentPart::Text(part) if part.extensions.is_empty())
        && let ContentPart::Text(part) = &system[0].content[0]
    {
        return Ok(Some(Value::String(part.text.clone())));
    }
    if system.len() == 1 && system[0].content.is_empty() && kept_empty(&system[0].extensions) {
        return Ok(Some(Value::Array(Vec::new())));
    }
    let mut blocks = Vec::new();
    for message in system {
        if message.content.is_empty() {
            let mut encoded = encode_part(&ContentPart::text(""))?;
            if let Value::Object(object) = &mut encoded {
                merge_kept(&message.extensions, object);
            }
            blocks.push(encoded);
            continue;
        }
        for (index, part) in message.content.iter().enumerate() {
            let mut encoded = encode_part(part)?;
            if index == 0
                && let Value::Object(object) = &mut encoded
            {
                merge_kept(&message.extensions, object);
            }
            blocks.push(encoded);
        }
    }
    Ok(Some(Value::Array(blocks)))
}

fn encode_messages(messages: &[Message]) -> Result<Vec<Value>, CodecError> {
    let mut encoded = Vec::new();
    let mut index = leading_channel(messages);
    while index < messages.len() {
        match messages[index].role {
            Role::System => {
                encoded.push(encode_role_message(&messages[index], "system")?);
                index += 1;
            }
            Role::Developer => {
                let folded = fold_developer(&messages[index]);
                if folded.role == Role::System {
                    encoded.push(encode_role_message(&folded, "system")?);
                } else {
                    encoded.push(encode_chat_message(&folded)?);
                }
                index += 1;
            }
            Role::Tool => {
                let start = index;
                while index < messages.len() && messages[index].role == Role::Tool {
                    index += 1;
                }
                encoded.push(encode_tool_group(&messages[start..index])?);
            }
            Role::User | Role::Assistant => {
                encoded.push(encode_chat_message(&messages[index])?);
                index += 1;
            }
        }
    }
    Ok(encoded)
}

fn encode_tool_group(messages: &[Message]) -> Result<Value, CodecError> {
    let mut content = Vec::new();
    let mut extensions = Extensions::new();
    for message in messages {
        extensions.absorb(&message.extensions);
        content.extend(encode_parts(&message.content)?);
    }
    let mut object = Object::new();
    object.insert("role".to_owned(), Value::String("user".to_owned()));
    object.insert("content".to_owned(), Value::Array(content));
    merge_kept(&extensions, &mut object);
    Ok(Value::Object(object))
}

fn encode_role_message(message: &Message, role: &str) -> Result<Value, CodecError> {
    let mut object = Object::new();
    object.insert("role".to_owned(), Value::String(role.to_owned()));
    if message.extensions.get(CONTENT_ABSENT).is_none() {
        object.insert(
            "content".to_owned(),
            Value::Array(encode_parts(&message.content)?),
        );
    }
    merge_kept(&message.extensions, &mut object);
    Ok(Value::Object(object))
}

fn encode_chat_message(message: &Message) -> Result<Value, CodecError> {
    let role = match message.role {
        Role::Assistant => "assistant",
        Role::User => "user",
        Role::System | Role::Developer | Role::Tool => "user",
    };
    let mut object = Object::new();
    object.insert("role".to_owned(), Value::String(role.to_owned()));
    object.insert(
        "content".to_owned(),
        Value::Array(encode_parts(&message.content)?),
    );
    merge_kept(&message.extensions, &mut object);
    Ok(Value::Object(object))
}

fn decode_body(value: Value, field: &'static str) -> Result<Vec<ContentPart>, CodecError> {
    match value {
        Value::String(text) => Ok(vec![ContentPart::text(text)]),
        Value::Array(items) => items.into_iter().map(decode_part).collect(),
        Value::Null => Ok(Vec::new()),
        _ => Err(CodecError::WrongType { field }),
    }
}

fn decode_part(value: Value) -> Result<ContentPart, CodecError> {
    let mut object = expect_object(value, "content")?;
    let kind = require_string(&mut object, "type")?;
    match kind.as_str() {
        "text" => Ok(ContentPart::Text(TextPart {
            text: require_string(&mut object, "text")?,
            extensions: Extensions::from_map(object),
        })),
        "image" => decode_image(object),
        "tool_use" => decode_tool_use(object),
        "tool_result" => decode_tool_result(object),
        "thinking" => {
            let text = take_string(&mut object, "thinking")?.unwrap_or_default();
            let signature = nonempty(take_string(&mut object, "signature")?);
            Ok(ContentPart::Thinking(ThinkingPart {
                text,
                signature,
                redacted: false,
                data: None,
                extensions: Extensions::from_map(object),
            }))
        }
        "redacted_thinking" => Ok(ContentPart::Thinking(ThinkingPart {
            text: String::new(),
            signature: None,
            redacted: true,
            data: take_string(&mut object, "data")?,
            extensions: Extensions::from_map(object),
        })),
        other => Ok(ContentPart::Unknown(UnknownPart {
            kind: other.to_owned(),
            extensions: Extensions::from_map(object),
        })),
    }
}

fn decode_image(mut object: Object) -> Result<ContentPart, CodecError> {
    let mut source_object =
        take_object(&mut object, "source")?.ok_or(CodecError::MissingField("source"))?;
    let kind = require_string(&mut source_object, "type")?;
    let source = match kind.as_str() {
        "base64" => ImageSource::Base64 {
            media_type: require_string(&mut source_object, "media_type")?,
            data: require_string(&mut source_object, "data")?,
        },
        "url" => ImageSource::Url {
            url: require_string(&mut source_object, "url")?,
        },
        other => {
            return Err(CodecError::Unsupported {
                message: format!("image source `{other}` is not supported"),
            });
        }
    };
    Ok(ContentPart::Image(ImagePart {
        source,
        detail: None,
        extensions: combine_extensions(source_object, object),
    }))
}

fn decode_tool_use(mut object: Object) -> Result<ContentPart, CodecError> {
    let id = require_string(&mut object, "id")?;
    let name = require_string(&mut object, "name")?;
    let input = object
        .remove("input")
        .unwrap_or(Value::Object(Object::new()));
    Ok(ContentPart::ToolCall(ToolCallPart {
        id,
        name,
        arguments: ToolArguments::Json { value: input },
        extensions: Extensions::from_map(object),
    }))
}

fn decode_tool_result(mut object: Object) -> Result<ContentPart, CodecError> {
    let id = require_string(&mut object, "tool_use_id")?;
    let is_error = take_bool(&mut object, "is_error")?.unwrap_or(false);
    let content = match object.remove("content") {
        Some(value) => decode_body(value, "content")?,
        None => Vec::new(),
    };
    Ok(ContentPart::ToolResult(ToolResultPart {
        id,
        is_error,
        content,
        extensions: Extensions::from_map(object),
    }))
}

fn encode_parts(parts: &[ContentPart]) -> Result<Vec<Value>, CodecError> {
    parts.iter().map(encode_part).collect()
}

fn encode_part(part: &ContentPart) -> Result<Value, CodecError> {
    let mut object = Object::new();
    match part {
        ContentPart::Text(part) => {
            object.insert("type".to_owned(), Value::String("text".to_owned()));
            object.insert("text".to_owned(), Value::String(part.text.clone()));
            part.extensions.merge_into(&mut object);
        }
        ContentPart::Image(part) => {
            object.insert("type".to_owned(), Value::String("image".to_owned()));
            object.insert("source".to_owned(), encode_image_source(&part.source));
            part.extensions.merge_into(&mut object);
        }
        ContentPart::ToolCall(part) => {
            object.insert("type".to_owned(), Value::String("tool_use".to_owned()));
            object.insert("id".to_owned(), Value::String(part.id.clone()));
            object.insert("name".to_owned(), Value::String(part.name.clone()));
            object.insert("input".to_owned(), encode_tool_input(&part.arguments)?);
            part.extensions.merge_into(&mut object);
        }
        ContentPart::ToolResult(part) => {
            object.insert("type".to_owned(), Value::String("tool_result".to_owned()));
            object.insert("tool_use_id".to_owned(), Value::String(part.id.clone()));
            if let Some(content) = encode_tool_result_content(&part.content)? {
                object.insert("content".to_owned(), content);
            }
            if part.is_error {
                object.insert("is_error".to_owned(), Value::Bool(true));
            }
            part.extensions.merge_into(&mut object);
        }
        ContentPart::Thinking(part) => encode_thinking(&mut object, part),
        ContentPart::Unknown(part) => {
            object.insert("type".to_owned(), Value::String(part.kind.clone()));
            part.extensions.merge_into(&mut object);
        }
    }
    Ok(Value::Object(object))
}

fn encode_thinking(object: &mut Object, part: &ThinkingPart) {
    if part.redacted {
        object.insert(
            "type".to_owned(),
            Value::String("redacted_thinking".to_owned()),
        );
        if let Some(data) = &part.data {
            object.insert("data".to_owned(), Value::String(data.clone()));
        }
    } else {
        object.insert("type".to_owned(), Value::String("thinking".to_owned()));
        object.insert("thinking".to_owned(), Value::String(part.text.clone()));
        if let Some(signature) = part.signature.as_ref().filter(|value| !value.is_empty()) {
            object.insert("signature".to_owned(), Value::String(signature.clone()));
        }
    }
    for (key, value) in part.extensions.iter() {
        if key != "cache_control" {
            object.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
}

fn encode_image_source(source: &ImageSource) -> Value {
    let mut object = Object::new();
    match source {
        ImageSource::Base64 { media_type, data } => {
            object.insert("type".to_owned(), Value::String("base64".to_owned()));
            object.insert("media_type".to_owned(), Value::String(media_type.clone()));
            object.insert("data".to_owned(), Value::String(data.clone()));
        }
        ImageSource::Url { url } => {
            object.insert("type".to_owned(), Value::String("url".to_owned()));
            object.insert("url".to_owned(), Value::String(url.clone()));
        }
    }
    Value::Object(object)
}

fn encode_tool_input(arguments: &ToolArguments) -> Result<Value, CodecError> {
    match arguments {
        ToolArguments::Json { value } => Ok(value.clone()),
        ToolArguments::Raw { text } if text.is_empty() => Ok(Value::Object(Object::new())),
        ToolArguments::Raw { text } => {
            serde_json::from_str(text).map_err(|_| CodecError::Unsupported {
                message: "tool arguments are not JSON".to_owned(),
            })
        }
    }
}

fn encode_tool_result_content(parts: &[ContentPart]) -> Result<Option<Value>, CodecError> {
    if parts.is_empty() {
        return Ok(None);
    }
    if let [ContentPart::Text(part)] = parts
        && part.extensions.is_empty()
    {
        return Ok(Some(Value::String(part.text.clone())));
    }
    Ok(Some(Value::Array(encode_parts(parts)?)))
}

fn decode_tools(value: Option<Value>) -> Result<Vec<Tool>, CodecError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    expect_array(value, "tools")?
        .into_iter()
        .map(decode_tool)
        .collect()
}

fn decode_tool(value: Value) -> Result<Tool, CodecError> {
    let mut object = expect_object(value, "tools")?;
    let name = require_string(&mut object, "name")?;
    let description = take_string(&mut object, "description")?;
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if kind.starts_with("advisor_") {
        object.remove("input_schema");
        return Ok(Tool {
            name,
            description,
            input_schema: empty_object_schema(),
            extensions: Extensions::from_map(object),
        });
    }
    let input_schema = object
        .remove("input_schema")
        .ok_or(CodecError::MissingField("input_schema"))?;
    Ok(Tool {
        name,
        description,
        input_schema,
        extensions: Extensions::from_map(object),
    })
}

fn empty_object_schema() -> Value {
    let mut schema = Object::new();
    schema.insert("type".to_owned(), Value::String("object".to_owned()));
    schema.insert("properties".to_owned(), Value::Object(Object::new()));
    Value::Object(schema)
}

fn encode_tools(tools: &[Tool]) -> Result<Vec<Value>, CodecError> {
    tools.iter().map(encode_tool).collect()
}

fn encode_tool(tool: &Tool) -> Result<Value, CodecError> {
    if let Some(kind) = tool
        .extensions
        .get("type")
        .and_then(Value::as_str)
        .filter(|kind| kind.starts_with("advisor_"))
    {
        let mut object = Object::new();
        object.insert("type".to_owned(), Value::String(kind.to_owned()));
        object.insert("name".to_owned(), Value::String(tool.name.clone()));
        if let Some(model) = tool.extensions.get("model").and_then(Value::as_str) {
            object.insert("model".to_owned(), Value::String(model.to_owned()));
        }
        return Ok(Value::Object(object));
    }
    let mut object = Object::new();
    object.insert("name".to_owned(), Value::String(tool.name.clone()));
    if let Some(description) = &tool.description {
        object.insert("description".to_owned(), Value::String(description.clone()));
    }
    let mut input_schema = tool.input_schema.clone();
    hofund_ir::fold_object_root(&mut input_schema);
    object.insert("input_schema".to_owned(), input_schema);
    tool.extensions.merge_into(&mut object);
    Ok(Value::Object(object))
}

fn decode_tool_choice(value: Value) -> Result<ToolChoice, CodecError> {
    match value {
        Value::String(text) => tool_choice_from_type(&text, Object::new()),
        Value::Object(mut object) => {
            let kind = require_string(&mut object, "type")?;
            tool_choice_from_type(&kind, object)
        }
        _ => Err(CodecError::WrongType {
            field: "tool_choice",
        }),
    }
}

fn tool_choice_from_type(kind: &str, mut object: Object) -> Result<ToolChoice, CodecError> {
    let mode = match kind {
        "auto" => ToolChoiceMode::Auto,
        "any" => ToolChoiceMode::Required,
        "none" => ToolChoiceMode::None,
        "tool" => ToolChoiceMode::Named {
            name: require_string(&mut object, "name")?,
        },
        other => {
            return Err(CodecError::Unsupported {
                message: format!("tool_choice `{other}` is not supported"),
            });
        }
    };
    Ok(ToolChoice {
        mode,
        extensions: Extensions::from_map(object),
    })
}

fn encode_tool_choice(choice: &ToolChoice) -> Value {
    let mut object = Object::new();
    match &choice.mode {
        ToolChoiceMode::Auto => {
            object.insert("type".to_owned(), Value::String("auto".to_owned()));
        }
        ToolChoiceMode::None => {
            object.insert("type".to_owned(), Value::String("none".to_owned()));
        }
        ToolChoiceMode::Required => {
            object.insert("type".to_owned(), Value::String("any".to_owned()));
        }
        ToolChoiceMode::Named { name } => {
            object.insert("type".to_owned(), Value::String("tool".to_owned()));
            object.insert("name".to_owned(), Value::String(name.clone()));
        }
    }
    choice.extensions.merge_into(&mut object);
    Value::Object(object)
}

fn decode_usage(mut object: Object) -> Result<Usage, CodecError> {
    let input_tokens = take_u64(&mut object, "input_tokens")?;
    let output_tokens = take_u64(&mut object, "output_tokens")?;
    let cache_read_tokens = take_u64(&mut object, "cache_read_input_tokens")?;
    let reported_write = take_u64(&mut object, "cache_creation_input_tokens")?;
    let reasoning_tokens = match take_object(&mut object, "output_tokens_details")? {
        Some(mut details) => {
            let reasoning = take_u64(&mut details, "thinking_tokens")?;
            if !details.is_empty() {
                object.insert("output_tokens_details".to_owned(), Value::Object(details));
            }
            reasoning
        }
        None => None,
    };
    let (five_minute, one_hour) = match take_object(&mut object, "cache_creation")? {
        Some(mut creation) => (
            take_u64(&mut creation, "ephemeral_5m_input_tokens")?,
            take_u64(&mut creation, "ephemeral_1h_input_tokens")?,
        ),
        None => (None, None),
    };
    let (cache_write_tokens, cache_write_5m_tokens, cache_write_1h_tokens) =
        hofund_ir::normalize_cache_write(reported_write, five_minute, one_hour);
    Ok(Usage {
        input_tokens,
        output_tokens,
        total_tokens: None,
        cache_read_tokens,
        cache_write_tokens,
        cache_write_5m_tokens,
        cache_write_1h_tokens,
        reasoning_tokens,
        advisor_calls: crate::advisor::calls_from(&mut object),
        extensions: Extensions::from_map(object),
    })
}

fn encode_usage(usage: &Usage) -> Value {
    let mut object = Object::new();
    insert_u64(&mut object, "input_tokens", usage.input_tokens);
    insert_u64(&mut object, "output_tokens", usage.output_tokens);
    let (total, five, hour) = hofund_ir::normalize_cache_write(
        usage.cache_write_tokens,
        usage.cache_write_5m_tokens,
        usage.cache_write_1h_tokens,
    );
    insert_u64(&mut object, "cache_creation_input_tokens", total);
    insert_u64(
        &mut object,
        "cache_read_input_tokens",
        usage.cache_read_tokens,
    );
    if let (Some(five), Some(hour)) = (five, hour)
        && (five > 0 || hour > 0)
    {
        let mut creation = Object::new();
        creation.insert("ephemeral_5m_input_tokens".to_owned(), Value::from(five));
        creation.insert("ephemeral_1h_input_tokens".to_owned(), Value::from(hour));
        object.insert("cache_creation".to_owned(), Value::Object(creation));
    }
    if let Some(reasoning) = usage.reasoning_tokens {
        let mut details = usage
            .extensions
            .get("output_tokens_details")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        details.insert("thinking_tokens".to_owned(), Value::from(reasoning));
        object.insert("output_tokens_details".to_owned(), Value::Object(details));
    }
    usage.extensions.merge_into(&mut object);
    Value::Object(object)
}

fn decode_stop_reason(token: &str) -> StopReason {
    match token {
        "end_turn" => StopReason::EndTurn,
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        "tool_use" => StopReason::ToolUse,
        "content_filter" => StopReason::ContentFilter,
        "refusal" => StopReason::Refusal,
        other => StopReason::Other(other.to_owned()),
    }
}

fn encode_stop_reason(reason: &StopReason) -> &str {
    match reason {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxTokens => "max_tokens",
        StopReason::StopSequence => "stop_sequence",
        StopReason::ToolUse => "tool_use",
        StopReason::ContentFilter => "content_filter",
        StopReason::Refusal => "refusal",
        StopReason::Other(token) => token.as_str(),
    }
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.is_empty())
}

fn decode_frame(frame: SseFrame) -> Result<Vec<StreamEvent>, CodecError> {
    if frame.data.trim().is_empty() {
        if frame.event.as_deref() == Some("ping") {
            return Ok(vec![StreamEvent::Ping(Ping::default())]);
        }
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(&frame.data)?;
    let Value::Object(mut object) = value else {
        let name = frame.event.unwrap_or_else(|| "message".to_owned());
        return Ok(vec![StreamEvent::Unknown(UnknownEvent {
            name,
            payload: value,
        })]);
    };
    let json_type = take_string(&mut object, "type")?;
    let name = frame
        .event
        .or(json_type)
        .unwrap_or_else(|| "message".to_owned());
    match name.as_str() {
        "message_start" => Ok(vec![decode_message_start(object)?]),
        "content_block_start" => decode_block_start(object),
        "content_block_delta" => Ok(decode_block_delta(object)?.into_iter().collect()),
        "content_block_stop" => Ok(vec![decode_block_stop(object)?]),
        "message_delta" => Ok(vec![decode_message_delta(object)?]),
        "message_stop" => Ok(vec![StreamEvent::MessageStop(MessageStop {
            extensions: Extensions::from_map(object),
        })]),
        "ping" => Ok(vec![StreamEvent::Ping(Ping {
            extensions: Extensions::from_map(object),
        })]),
        _ => Ok(vec![StreamEvent::Unknown(UnknownEvent {
            name,
            payload: Value::Object(object),
        })]),
    }
}

fn decode_message_start(mut event: Object) -> Result<StreamEvent, CodecError> {
    let mut message =
        take_object(&mut event, "message")?.ok_or(CodecError::MissingField("message"))?;
    let _ = message.remove("type");
    let _ = message.remove("role");
    let _ = message.remove("content");
    let _ = message.remove("stop_reason");
    let _ = message.remove("stop_sequence");
    let id = take_string(&mut message, "id")?;
    let model = take_string(&mut message, "model")?;
    let usage = match take_object(&mut message, "usage")? {
        Some(usage) => Some(decode_usage(usage)?),
        None => None,
    };
    Ok(StreamEvent::MessageStart(MessageStart {
        id,
        model,
        usage,
        extensions: combine_extensions(message, event),
    }))
}

fn decode_block_start(mut event: Object) -> Result<Vec<StreamEvent>, CodecError> {
    let index = require_index(&mut event, "index")?;
    let mut block = take_object(&mut event, "content_block")?
        .ok_or(CodecError::MissingField("content_block"))?;
    let kind = require_string(&mut block, "type")?;
    let mut deltas = Vec::new();
    let started = match kind.as_str() {
        "text" => {
            let text = take_string(&mut block, "text")?.unwrap_or_default();
            if !text.is_empty() {
                deltas.push(StreamEvent::TextDelta(TextDelta {
                    index,
                    text,
                    extensions: Extensions::new(),
                }));
            }
            BlockStart::Text
        }
        "thinking" => {
            let text = take_string(&mut block, "thinking")?.unwrap_or_default();
            let signature = nonempty(take_string(&mut block, "signature")?);
            if !text.is_empty() {
                deltas.push(StreamEvent::ThinkingDelta(ThinkingDelta {
                    index,
                    text,
                    extensions: Extensions::new(),
                }));
            }
            if let Some(signature) = signature {
                deltas.push(StreamEvent::SignatureDelta(SignatureDelta {
                    index,
                    signature,
                    extensions: Extensions::new(),
                }));
            }
            BlockStart::Thinking {
                redacted: false,
                data: None,
            }
        }
        "redacted_thinking" => BlockStart::Thinking {
            redacted: true,
            data: take_string(&mut block, "data")?,
        },
        "tool_use" => {
            let id = require_string(&mut block, "id")?;
            let name = require_string(&mut block, "name")?;
            if let Some(input) = block.remove("input")
                && !json_is_empty(&input)
            {
                deltas.push(StreamEvent::ToolArgumentsDelta(ToolArgumentsDelta {
                    index,
                    partial_json: serde_json::to_string(&input)?,
                    extensions: Extensions::new(),
                }));
            }
            BlockStart::ToolCall { id, name }
        }
        other => BlockStart::Unknown {
            kind: other.to_owned(),
        },
    };
    let mut events = vec![StreamEvent::ContentBlockStart(ContentBlockStart {
        index,
        block: started,
        extensions: combine_extensions(block, event),
    })];
    events.extend(deltas);
    Ok(events)
}

fn json_is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(object) if object.is_empty() => true,
        _ => false,
    }
}

fn decode_block_delta(mut event: Object) -> Result<Option<StreamEvent>, CodecError> {
    let index = require_index(&mut event, "index")?;
    let mut delta = take_object(&mut event, "delta")?.ok_or(CodecError::MissingField("delta"))?;
    let kind = require_string(&mut delta, "type")?;
    match kind.as_str() {
        "text_delta" => {
            let text = require_string(&mut delta, "text")?;
            Ok(Some(StreamEvent::TextDelta(TextDelta {
                index,
                text,
                extensions: combine_extensions(delta, event),
            })))
        }
        "thinking_delta" => {
            let text = require_string(&mut delta, "thinking")?;
            Ok(Some(StreamEvent::ThinkingDelta(ThinkingDelta {
                index,
                text,
                extensions: combine_extensions(delta, event),
            })))
        }
        "signature_delta" => {
            let signature = require_string(&mut delta, "signature")?;
            if signature.is_empty() {
                return Ok(None);
            }
            Ok(Some(StreamEvent::SignatureDelta(SignatureDelta {
                index,
                signature,
                extensions: combine_extensions(delta, event),
            })))
        }
        "input_json_delta" => {
            let partial_json = require_string(&mut delta, "partial_json")?;
            Ok(Some(StreamEvent::ToolArgumentsDelta(ToolArgumentsDelta {
                index,
                partial_json,
                extensions: combine_extensions(delta, event),
            })))
        }
        other => {
            delta.insert("type".to_owned(), Value::String(other.to_owned()));
            event.insert("index".to_owned(), Value::from(index));
            event.insert("delta".to_owned(), Value::Object(delta));
            Ok(Some(StreamEvent::Unknown(UnknownEvent {
                name: "content_block_delta".to_owned(),
                payload: Value::Object(event),
            })))
        }
    }
}

fn decode_block_stop(mut event: Object) -> Result<StreamEvent, CodecError> {
    let index = require_index(&mut event, "index")?;
    Ok(StreamEvent::ContentBlockStop(ContentBlockStop {
        index,
        extensions: Extensions::from_map(event),
    }))
}

fn decode_message_delta(mut event: Object) -> Result<StreamEvent, CodecError> {
    let mut delta = take_object(&mut event, "delta")?.unwrap_or_default();
    let stop_reason = take_string(&mut delta, "stop_reason")?;
    let stop_sequence = nonempty(take_string(&mut delta, "stop_sequence")?);
    let usage = match take_object(&mut event, "usage")? {
        Some(usage) => Some(decode_usage(usage)?),
        None => None,
    };
    let stop = stop_reason.map(|reason| Stop {
        reason: decode_stop_reason(&reason),
        sequence: stop_sequence,
    });
    Ok(StreamEvent::MessageDelta(MessageDelta {
        stop,
        usage,
        extensions: combine_extensions(delta, event),
    }))
}

fn encode_stream(events: &[StreamEvent]) -> Result<Vec<u8>, CodecError> {
    let mut encoder = Encoder::default();
    let mut out = Vec::new();
    for event in events {
        out.extend(encoder.push(event)?);
    }
    out.extend(encoder.finish()?);
    Ok(out)
}

#[derive(Default)]
struct Encoder {
    out: Vec<u8>,
    started: BTreeSet<u32>,
    open: BTreeSet<u32>,
    saw_message: bool,
    /// A `message_start` has already gone on the wire (placeholder or real).
    start_written: bool,
    last_ping: Option<std::time::Instant>,
    stop: Option<Stop>,
    usage: Option<Usage>,
    have_usage: bool,
    extensions: Extensions,
    terminal: bool,
}

impl crate::StreamEncoder for Encoder {
    fn push(&mut self, event: &StreamEvent) -> Result<Vec<u8>, CodecError> {
        let before = self.out.len();
        self.push_event(event)?;
        Ok(self.out.split_off(before))
    }

    fn finish(&mut self) -> Result<Vec<u8>, CodecError> {
        let before = self.out.len();
        self.flush_terminal(&Extensions::new())?;
        Ok(self.out.split_off(before))
    }
}

impl Encoder {
    fn push_event(&mut self, event: &StreamEvent) -> Result<(), CodecError> {
        match event {
            StreamEvent::MessageStart(start) => {
                self.saw_message = true;
                if self.start_written {
                    if let Some(usage) = &start.usage {
                        match &mut self.usage {
                            Some(existing) => existing.merge_from(usage),
                            None => self.usage = Some(usage.clone()),
                        }
                        self.have_usage = true;
                    }
                    return Ok(());
                }
                self.start_written = true;
                write_json(&mut self.out, "message_start", &encode_message_start(start))
            }
            StreamEvent::ContentBlockStart(start) => {
                self.started.insert(start.index);
                self.open.insert(start.index);
                write_json(
                    &mut self.out,
                    "content_block_start",
                    &encode_block_start(start),
                )
            }
            StreamEvent::TextDelta(delta) => {
                self.ensure_start(delta.index, &BlockStart::Text)?;
                write_json(
                    &mut self.out,
                    "content_block_delta",
                    &text_delta_json(delta),
                )
            }
            StreamEvent::ThinkingDelta(delta) => {
                self.ensure_start(
                    delta.index,
                    &BlockStart::Thinking {
                        redacted: false,
                        data: None,
                    },
                )?;
                write_json(
                    &mut self.out,
                    "content_block_delta",
                    &thinking_delta_json(delta),
                )
            }
            StreamEvent::SignatureDelta(delta) => {
                if delta.signature.is_empty() {
                    return Ok(());
                }
                self.ensure_start(
                    delta.index,
                    &BlockStart::Thinking {
                        redacted: false,
                        data: None,
                    },
                )?;
                write_json(
                    &mut self.out,
                    "content_block_delta",
                    &signature_delta_json(delta),
                )
            }
            StreamEvent::ToolArgumentsDelta(delta) => {
                self.ensure_start(
                    delta.index,
                    &BlockStart::ToolCall {
                        id: String::new(),
                        name: String::new(),
                    },
                )?;
                write_json(
                    &mut self.out,
                    "content_block_delta",
                    &arguments_delta_json(delta),
                )
            }
            StreamEvent::ContentBlockStop(stop) => {
                self.open.remove(&stop.index);
                write_json(&mut self.out, "content_block_stop", &block_stop_json(stop))
            }
            StreamEvent::MessageDelta(delta) => {
                self.saw_message = true;
                if let Some(stop) = &delta.stop {
                    self.stop = Some(stop.clone());
                }
                if let Some(usage) = &delta.usage {
                    match &mut self.usage {
                        Some(existing) => existing.merge_from(usage),
                        None => self.usage = Some(usage.clone()),
                    }
                    self.have_usage = true;
                }
                self.extensions.absorb(&delta.extensions);
                Ok(())
            }
            StreamEvent::MessageStop(stop) => self.flush_terminal(&stop.extensions),
            StreamEvent::Ping(ping) => write_json(&mut self.out, "ping", &ping_json(ping)),
            StreamEvent::StillWorking(_) => self.write_still_working(),
            StreamEvent::Unknown(event) => {
                let data = serde_json::to_string(&event.payload)?;
                sse::write_event(&mut self.out, Some(&event.name), &data);
                Ok(())
            }
        }
    }

    /// Anthropic: at most one `ping` per minute after `message_start`;
    /// earlier ticks and ticks before a start are SSE comments.
    fn write_still_working(&mut self) -> Result<(), CodecError> {
        const PING_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
        let now = std::time::Instant::now();
        if self.start_written
            && self
                .last_ping
                .is_none_or(|last| now.duration_since(last) >= PING_EVERY)
        {
            self.last_ping = Some(now);
            return write_json(&mut self.out, "ping", &ping_json(&Ping::default()));
        }
        crate::sse::write_comment(&mut self.out, "keepalive");
        Ok(())
    }

    fn ensure_start(&mut self, index: u32, block: &BlockStart) -> Result<(), CodecError> {
        if self.started.insert(index) {
            self.open.insert(index);
            let start = ContentBlockStart {
                index,
                block: block.clone(),
                extensions: Extensions::new(),
            };
            write_json(
                &mut self.out,
                "content_block_start",
                &encode_block_start(&start),
            )?;
        }
        Ok(())
    }

    /// One `message_delta` after every open block has stopped, then `message_stop`.
    fn flush_terminal(&mut self, stop_extensions: &Extensions) -> Result<(), CodecError> {
        if self.terminal {
            return Ok(());
        }
        if !self.saw_message && self.open.is_empty() && self.stop.is_none() && !self.have_usage {
            return Ok(());
        }
        let indexes: Vec<u32> = self.open.iter().copied().collect();
        for index in indexes {
            self.open.remove(&index);
            let stop = ContentBlockStop {
                index,
                extensions: Extensions::new(),
            };
            write_json(&mut self.out, "content_block_stop", &block_stop_json(&stop))?;
        }
        let usage = if self.have_usage {
            self.usage.clone().unwrap_or_default()
        } else {
            Usage {
                output_tokens: Some(0),
                ..Usage::default()
            }
        };
        let delta = MessageDelta {
            stop: self.stop.clone(),
            usage: Some(usage),
            extensions: self.extensions.clone(),
        };
        write_json(&mut self.out, "message_delta", &message_delta_json(&delta))?;
        let stop = MessageStop {
            extensions: stop_extensions.clone(),
        };
        write_json(&mut self.out, "message_stop", &message_stop_json(&stop))?;
        self.terminal = true;
        Ok(())
    }
}

fn anthropic_message_id(id: Option<&str>) -> String {
    match id {
        Some(id) if id.starts_with("msg_") => id.to_owned(),
        Some(id) if !id.is_empty() => format!("msg_{id}"),
        _ => "msg_local".to_owned(),
    }
}

fn encode_message_start(start: &MessageStart) -> Value {
    let mut message = Object::new();
    message.insert(
        "id".to_owned(),
        Value::String(anthropic_message_id(start.id.as_deref())),
    );
    message.insert("type".to_owned(), Value::String("message".to_owned()));
    message.insert("role".to_owned(), Value::String("assistant".to_owned()));
    message.insert("content".to_owned(), Value::Array(Vec::new()));
    if let Some(model) = &start.model {
        message.insert("model".to_owned(), Value::String(model.clone()));
    }
    message.insert("stop_reason".to_owned(), Value::Null);
    message.insert("stop_sequence".to_owned(), Value::Null);
    let usage = start.usage.clone().unwrap_or(Usage {
        input_tokens: Some(0),
        output_tokens: Some(0),
        ..Usage::default()
    });
    message.insert("usage".to_owned(), encode_usage(&usage));
    let mut event = Object::new();
    event.insert("type".to_owned(), Value::String("message_start".to_owned()));
    event.insert("message".to_owned(), Value::Object(message));
    start.extensions.merge_into(&mut event);
    Value::Object(event)
}

fn encode_block_start(start: &ContentBlockStart) -> Value {
    let block = match &start.block {
        BlockStart::Text => object_with_type("text", "text", ""),
        BlockStart::Thinking {
            redacted: false, ..
        } => object_with_type("thinking", "thinking", ""),
        BlockStart::Thinking {
            redacted: true,
            data,
        } => {
            let mut block = Object::new();
            block.insert(
                "type".to_owned(),
                Value::String("redacted_thinking".to_owned()),
            );
            if let Some(data) = data {
                block.insert("data".to_owned(), Value::String(data.clone()));
            }
            block
        }
        BlockStart::ToolCall { id, name } => {
            let mut block = Object::new();
            block.insert("type".to_owned(), Value::String("tool_use".to_owned()));
            block.insert("id".to_owned(), Value::String(id.clone()));
            block.insert("name".to_owned(), Value::String(name.clone()));
            block.insert("input".to_owned(), Value::Object(Object::new()));
            block
        }
        BlockStart::Unknown { kind } => {
            let mut block = Object::new();
            block.insert("type".to_owned(), Value::String(kind.clone()));
            block
        }
    };
    let mut event = Object::new();
    event.insert(
        "type".to_owned(),
        Value::String("content_block_start".to_owned()),
    );
    event.insert("index".to_owned(), Value::from(start.index));
    event.insert("content_block".to_owned(), Value::Object(block));
    start.extensions.merge_into(&mut event);
    Value::Object(event)
}

fn object_with_type(kind: &str, field: &str, value: &str) -> Object {
    let mut block = Object::new();
    block.insert("type".to_owned(), Value::String(kind.to_owned()));
    block.insert(field.to_owned(), Value::String(value.to_owned()));
    block
}

fn text_delta_json(delta: &TextDelta) -> Value {
    delta_event(
        delta.index,
        "text_delta",
        "text",
        &delta.text,
        &delta.extensions,
    )
}

fn thinking_delta_json(delta: &ThinkingDelta) -> Value {
    delta_event(
        delta.index,
        "thinking_delta",
        "thinking",
        &delta.text,
        &delta.extensions,
    )
}

fn signature_delta_json(delta: &SignatureDelta) -> Value {
    delta_event(
        delta.index,
        "signature_delta",
        "signature",
        &delta.signature,
        &delta.extensions,
    )
}

fn arguments_delta_json(delta: &ToolArgumentsDelta) -> Value {
    delta_event(
        delta.index,
        "input_json_delta",
        "partial_json",
        &delta.partial_json,
        &delta.extensions,
    )
}

fn delta_event(index: u32, kind: &str, field: &str, value: &str, extensions: &Extensions) -> Value {
    let mut inner = Object::new();
    inner.insert("type".to_owned(), Value::String(kind.to_owned()));
    inner.insert(field.to_owned(), Value::String(value.to_owned()));
    let mut event = Object::new();
    event.insert(
        "type".to_owned(),
        Value::String("content_block_delta".to_owned()),
    );
    event.insert("index".to_owned(), Value::from(index));
    event.insert("delta".to_owned(), Value::Object(inner));
    extensions.merge_into(&mut event);
    Value::Object(event)
}

fn block_stop_json(stop: &ContentBlockStop) -> Value {
    let mut event = Object::new();
    event.insert(
        "type".to_owned(),
        Value::String("content_block_stop".to_owned()),
    );
    event.insert("index".to_owned(), Value::from(stop.index));
    stop.extensions.merge_into(&mut event);
    Value::Object(event)
}

fn message_delta_json(delta: &MessageDelta) -> Value {
    let mut inner = Object::new();
    if let Some(stop) = &delta.stop {
        inner.insert(
            "stop_reason".to_owned(),
            Value::String(encode_stop_reason(&stop.reason).to_owned()),
        );
        inner.insert(
            "stop_sequence".to_owned(),
            stop.sequence.clone().map_or(Value::Null, Value::String),
        );
    }
    let mut event = Object::new();
    event.insert("type".to_owned(), Value::String("message_delta".to_owned()));
    event.insert("delta".to_owned(), Value::Object(inner));
    if let Some(usage) = &delta.usage {
        event.insert("usage".to_owned(), encode_usage(usage));
    }
    delta.extensions.merge_into(&mut event);
    Value::Object(event)
}

fn message_stop_json(stop: &MessageStop) -> Value {
    let mut event = Object::new();
    event.insert("type".to_owned(), Value::String("message_stop".to_owned()));
    stop.extensions.merge_into(&mut event);
    Value::Object(event)
}

fn ping_json(ping: &Ping) -> Value {
    let mut event = Object::new();
    event.insert("type".to_owned(), Value::String("ping".to_owned()));
    ping.extensions.merge_into(&mut event);
    Value::Object(event)
}

fn write_json(out: &mut Vec<u8>, event: &str, value: &Value) -> Result<(), CodecError> {
    let data = serde_json::to_string(value)?;
    sse::write_event(out, Some(event), &data);
    Ok(())
}

fn encode_error(status: u16, message: &str) -> Vec<u8> {
    let kind = match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ => "api_error",
    };
    serde_json::to_vec(&serde_json::json!({
        "type": "error",
        "error": { "type": kind, "message": message }
    }))
    .unwrap_or_else(|_| {
        b"{\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"request failed\"}}"
            .to_vec()
    })
}
