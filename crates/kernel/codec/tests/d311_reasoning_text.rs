//! D-311: Chat `reasoning_text` is thinking on whole and streamed replies.

use hofund_codec::{
    AnthropicMessages, Codec, GenerativeLanguage, OpenAiChat, OpenAiResponses,
    responses_empty::{ChatStreamCheck, chat_response_empty},
};
use hofund_ir::{ContentPart, Message, Response, assemble};
use serde_json::Value;

const THOUGHT: &str = "The model is checking the request.";

fn thinking(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Thinking(part) => Some(part.text.as_str()),
            _ => None,
        })
        .collect()
}

fn visible_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text(part) => Some(part.text.as_str()),
            _ => None,
        })
        .collect()
}

fn whole_with_fields(fields: &str) -> Response {
    let body = format!(
        r#"{{"id":"c1","object":"chat.completion","model":"m1","choices":[{{"index":0,"message":{{"role":"assistant","content":"answer",{fields}}},"finish_reason":"stop"}}]}}"#
    );
    OpenAiChat.decode_response(body.as_bytes()).expect("whole")
}

fn stream_with_fields(fields: &str) -> Vec<hofund_ir::StreamEvent> {
    let body = format!(
        "data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"m1\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"answer\",{fields}}}}}]}}\n\ndata: [DONE]\n\n"
    );
    OpenAiChat.decode_stream(body.as_bytes()).expect("stream")
}

#[test]
fn d311_stream_delta_is_thinking_and_survives_translation() {
    let events = stream_with_fields(&format!(r#""reasoning_text":"{THOUGHT}""#));
    let response = assemble(&events);
    assert_eq!(thinking(&response.message), THOUGHT);
    assert_eq!(visible_text(&response.message), "answer");

    let responses = String::from_utf8(OpenAiResponses.encode_stream(&events).expect("responses"))
        .expect("utf8");
    assert!(responses.contains("response.reasoning_summary_text.delta"));
    assert!(responses.contains(THOUGHT));
    assert!(responses.contains("answer"));

    let messages = String::from_utf8(AnthropicMessages.encode_stream(&events).expect("messages"))
        .expect("utf8");
    assert!(messages.contains("thinking_delta"));
    assert!(messages.contains(THOUGHT));
    assert!(messages.contains("answer"));

    let generative = String::from_utf8(
        GenerativeLanguage
            .encode_stream(&events)
            .expect("generative"),
    )
    .expect("utf8");
    assert!(generative.contains(THOUGHT));
    assert!(generative.contains("answer"));
}

#[test]
fn d311_whole_message_is_thinking_and_survives_translation() {
    let response = whole_with_fields(&format!(r#""reasoning_text":"{THOUGHT}""#));
    assert_eq!(thinking(&response.message), THOUGHT);
    assert_eq!(visible_text(&response.message), "answer");

    let responses: Value = serde_json::from_slice(
        &OpenAiResponses
            .encode_response(&response)
            .expect("responses"),
    )
    .expect("json");
    assert_eq!(responses["output"][0]["summary"][0]["text"], THOUGHT);
    assert_eq!(responses["output"][1]["content"][0]["text"], "answer");

    let messages: Value = serde_json::from_slice(
        &AnthropicMessages
            .encode_response(&response)
            .expect("messages"),
    )
    .expect("json");
    assert_eq!(messages["content"][0]["thinking"], THOUGHT);
    assert_eq!(messages["content"][1]["text"], "answer");

    let generative: Value = serde_json::from_slice(
        &GenerativeLanguage
            .encode_response(&response)
            .expect("generative"),
    )
    .expect("json");
    assert_eq!(
        generative["candidates"][0]["content"]["parts"][0]["text"],
        THOUGHT
    );
    assert_eq!(
        generative["candidates"][0]["content"]["parts"][0]["thought"],
        true
    );
    assert_eq!(
        generative["candidates"][0]["content"]["parts"][1]["text"],
        "answer"
    );
}

#[test]
fn d311_existing_reasoning_fields_keep_precedence() {
    for fields in [
        r#""reasoning_content":"primary","reasoning_text":"fallback""#,
        r#""reasoning":"primary","reasoning_text":"fallback""#,
    ] {
        assert_eq!(thinking(&whole_with_fields(fields).message), "primary");
        let events = stream_with_fields(fields);
        assert_eq!(thinking(&assemble(&events).message), "primary");
    }
}

#[test]
fn d311_empty_existing_reasoning_fields_fall_back() {
    let fields = format!(r#""reasoning_content":"","reasoning":"","reasoning_text":"{THOUGHT}""#);
    assert_eq!(thinking(&whole_with_fields(&fields).message), THOUGHT);
    let fields = format!(r#""reasoning_content":"","reasoning":"","reasoning_text":"{THOUGHT}""#);
    let events = stream_with_fields(&fields);
    assert_eq!(thinking(&assemble(&events).message), THOUGHT);
}

fn assert_normal_thought(message: &Message) {
    let thoughts: Vec<_> = message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Thinking(part) => Some(part),
            _ => None,
        })
        .collect();
    assert_eq!(thoughts.len(), 1);
    assert_eq!(thoughts[0].text, THOUGHT);
    assert!(!thoughts[0].redacted);
    assert!(thoughts[0].data.is_none());
}

#[test]
fn d311_textless_reasoning_values_fall_back() {
    for reasoning in [
        r#"{"detail":true}"#,
        "7",
        r#"[{"detail":true}]"#,
        r#"{"text":"structured"}"#,
        r#"[{"text":"structured"}]"#,
    ] {
        let fields = format!(r#""reasoning":{reasoning},"reasoning_text":"{THOUGHT}""#);
        let events = stream_with_fields(&fields);
        assert!(events.iter().all(|event| !matches!(
            event,
            hofund_ir::StreamEvent::ContentBlockStart(start)
                if matches!(&start.block, hofund_ir::BlockStart::Thinking { redacted: true, .. })
        )));
        let response = assemble(&events);
        assert_normal_thought(&response.message);

        let chat: Value = serde_json::from_slice(
            &OpenAiChat
                .encode_response(&response)
                .expect("chat encoding"),
        )
        .expect("json");
        assert_eq!(chat["choices"][0]["message"]["reasoning_content"], THOUGHT);

        let messages: Value = serde_json::from_slice(
            &AnthropicMessages
                .encode_response(&response)
                .expect("messages encoding"),
        )
        .expect("json");
        let content = messages["content"].as_array().expect("content");
        assert!(
            content
                .iter()
                .any(|part| { part["type"] == "thinking" && part["thinking"] == THOUGHT })
        );
        assert!(
            content
                .iter()
                .all(|part| part["type"] != "redacted_thinking")
        );

        let message_stream = String::from_utf8(
            AnthropicMessages
                .encode_stream(&events)
                .expect("messages stream"),
        )
        .expect("utf8");
        assert!(message_stream.contains("thinking_delta"));
        assert!(message_stream.contains(THOUGHT));
        assert!(!message_stream.contains("redacted_thinking"));
        assert_normal_thought(&whole_with_fields(&fields).message);
    }
}

#[test]
fn d311_non_string_reasoning_without_fallback_is_unchanged() {
    let fields = r#""reasoning":{"text":"structured"}"#;
    assert_eq!(thinking(&whole_with_fields(fields).message), "structured");
    let events = stream_with_fields(fields);
    assert_eq!(thinking(&assemble(&events).message), "structured");
}

#[test]
fn d311_whole_reasoning_only_reply_is_not_empty() {
    let body = format!(
        r#"{{"id":"c1","object":"chat.completion","model":"m1","choices":[{{"index":0,"message":{{"role":"assistant","content":"","reasoning_text":"{THOUGHT}"}}}}]}}"#
    );
    let response = OpenAiChat.decode_response(body.as_bytes()).expect("whole");
    assert_eq!(thinking(&response.message), THOUGHT);
    assert!(!chat_response_empty(&response));
}

#[test]
fn d311_reasoning_only_raw_stream_is_a_reply() {
    let mut check = ChatStreamCheck::default();
    check.observe(
        format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"reasoning_text\":\"{THOUGHT}\"}}}}]}}\n\n"
        )
        .as_bytes(),
    );
    check.observe(b"data: [DONE]\n\n");
    check.finish();
    assert!(check.has_reply());
    assert!(!check.has_said());
    assert!(check.empty_usage().is_none());
}

#[test]
fn d311_request_history_reasoning_text_is_thinking() {
    let body = format!(
        r#"{{"model":"m1","messages":[{{"role":"assistant","content":"answer","reasoning_text":"{THOUGHT}"}},{{"role":"user","content":"next"}}]}}"#
    );
    let request = OpenAiChat.decode_request(body.as_bytes()).expect("request");
    assert_eq!(thinking(&request.messages[0]), THOUGHT);
    let encoded = GenerativeLanguage.encode_request(&request).expect("encode");
    let body: Value = serde_json::from_slice(&encoded).expect("json");
    assert_eq!(body["contents"][0]["parts"][0]["text"], THOUGHT);
    assert_eq!(body["contents"][0]["parts"][0]["thought"], true);
}
