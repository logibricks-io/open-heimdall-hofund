//! D-310: whole replies show thoughts only when the client requested them.

use hofund_codec::{AnthropicMessages, Codec, GenerativeLanguage, OpenAiChat};
use hofund_ir::Response;
use serde_json::{Value, json};

fn chat_response(thinking: &str, text: Option<&str>) -> Response {
    let content = text.map_or(Value::Null, |text| json!(text));
    OpenAiChat
        .decode_response(
            serde_json::to_vec(&json!({
                "id": "chat-1",
                "model": "m1",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": content,
                        "reasoning_content": thinking
                    },
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 10,
                    "completion_tokens": 5,
                    "completion_tokens_details": {"reasoning_tokens": 2}
                }
            }))
            .expect("serialize")
            .as_slice(),
        )
        .expect("decode Chat response")
}

fn messages_response() -> Response {
    AnthropicMessages
        .decode_response(
            serde_json::to_vec(&json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "model": "m1",
                "content": [
                    {"type": "thinking", "thinking": "think", "signature": "sig"},
                    {"type": "text", "text": "Sure"}
                ],
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 5,
                    "output_tokens_details": {"thinking_tokens": 2}
                }
            }))
            .expect("serialize")
            .as_slice(),
        )
        .expect("decode Messages response")
}

fn request(generation_config: &str) -> hofund_ir::Request {
    GenerativeLanguage
        .decode_request(
            format!(
                r#"{{"contents":[{{"role":"user","parts":[{{"text":"hi"}}]}}]{generation_config}}}"#
            )
            .as_bytes(),
        )
        .expect("decode request")
}

fn rendered(request: &hofund_ir::Request, response: &Response) -> Value {
    let mut response = response.clone();
    response.strip_extensions();
    serde_json::from_slice(
        &GenerativeLanguage
            .encode_response_for(request, &response)
            .expect("encode response"),
    )
    .expect("response JSON")
}

fn assert_reply(reply: &Value, include_thoughts: bool) {
    assert_eq!(reply["candidates"].as_array().map(Vec::len), Some(1));
    let parts = reply["candidates"][0]["content"]["parts"]
        .as_array()
        .expect("parts");
    let thought = parts
        .iter()
        .filter(|part| part["thought"] == json!(true))
        .filter_map(|part| part["text"].as_str())
        .collect::<String>();
    let text = parts
        .iter()
        .filter(|part| part["thought"] != json!(true))
        .filter_map(|part| part["text"].as_str())
        .collect::<String>();
    assert_eq!(text, "Sure", "{reply}");
    assert_eq!(
        thought,
        if include_thoughts { "think" } else { "" },
        "{reply}"
    );
    assert_eq!(reply["usageMetadata"]["thoughtsTokenCount"], json!(2));
}

#[test]
fn d310_thoughts_only_when_requested() {
    for (upstream, response) in [
        ("Chat", chat_response("think", Some("Sure"))),
        ("Messages", messages_response()),
    ] {
        for (name, config, included) in [
            ("no generationConfig", "", false),
            (
                "budget alone",
                r#","generationConfig":{"thinkingConfig":{"thinkingBudget":-1}}"#,
                false,
            ),
            (
                "includeThoughts false",
                r#","generationConfig":{"thinkingConfig":{"thinkingBudget":1024,"includeThoughts":false}}"#,
                false,
            ),
            (
                "includeThoughts true",
                r#","generationConfig":{"thinkingConfig":{"thinkingBudget":-1,"includeThoughts":true}}"#,
                true,
            ),
        ] {
            let reply = rendered(&request(config), &response);
            assert_reply(&reply, included);
            assert_eq!(
                reply["candidates"][0]["finishReason"],
                json!("STOP"),
                "{upstream}, {name}"
            );
        }
    }
}

#[test]
fn d310_thoughts_only_reply_keeps_candidate() {
    let reply = rendered(&request(""), &chat_response("think", None));
    assert_eq!(reply["candidates"].as_array().map(Vec::len), Some(1));
    assert_eq!(reply["candidates"][0]["content"]["role"], json!("model"));
    assert_eq!(reply["candidates"][0]["content"]["parts"], json!([]));
    assert_eq!(reply["candidates"][0]["finishReason"], json!("STOP"));
    assert_eq!(reply["usageMetadata"]["thoughtsTokenCount"], json!(2));
}

#[test]
fn d310_thoughts_stream_still_carries_them() {
    let events = OpenAiChat
        .decode_stream(
            concat!(
                "data: {\"id\":\"chat-1\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"think\"}}]}\n\n",
                "data: {\"id\":\"chat-1\",\"choices\":[{\"delta\":{\"content\":\"Sure\"}}]}\n\n",
                "data: {\"id\":\"chat-1\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes(),
        )
        .expect("decode Chat stream");
    let encoded = GenerativeLanguage
        .encode_stream(&events)
        .expect("encode stream");
    let text = String::from_utf8(encoded).expect("UTF-8");
    assert!(
        text.contains(r#"{"thought":true,"text":"think"}"#),
        "{text}"
    );
    assert!(text.contains(r#"{"text":"Sure"}"#), "{text}");
}
