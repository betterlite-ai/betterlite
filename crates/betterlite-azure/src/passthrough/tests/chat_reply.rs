use betterlite_logging::logging_pre_post::args::RawBody;
use betterlite_models::decisions::Json;
use betterlite_openai::chat_choices::reply::ResponseReply;
use betterlite_openai::compatible_wire::LogInput;
use betterlite_openai::openai_base_config::{Headers, Object};

use crate::passthrough::chat_reply::OpenAiChatReplyProjection;
use crate::passthrough::logging::ChatReplyProjection as _;

const CHAT_COMPLETION: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":7,"model":"my-deployment","choices":[{"index":0,"message":{"role":"assistant","content":"hey"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;

fn project(body: &[u8]) -> Option<Object> {
    let headers = Headers::new();
    let reply = ResponseReply {
        status: 200,
        headers: &headers,
        body,
    };
    let input = LogInput {
        messages: Json::Null,
        data: RawBody::default(),
    };
    OpenAiChatReplyProjection.project_chat_reply("my-deployment", &reply, input)
}

#[test]
fn chat_reply_projection_decodes_a_chat_completion() {
    let projected = project(CHAT_COMPLETION.as_bytes()).expect("a chat completion projects");
    assert_eq!(
        projected.get("id").and_then(serde_json::Value::as_str),
        Some("chatcmpl-1")
    );
    assert_eq!(
        projected.get("object").and_then(serde_json::Value::as_str),
        Some("chat.completion")
    );
    assert_eq!(
        projected.get("created").and_then(serde_json::Value::as_i64),
        Some(7)
    );
    assert_eq!(
        projected.get("model").and_then(serde_json::Value::as_str),
        Some("my-deployment")
    );
    let choice = projected
        .get("choices")
        .and_then(|value| value.get(0_usize))
        .expect("one choice");
    assert_eq!(
        choice
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(serde_json::Value::as_str),
        Some("hey")
    );
    assert_eq!(
        choice
            .get("finish_reason")
            .and_then(serde_json::Value::as_str),
        Some("stop")
    );
}

#[test]
fn chat_reply_projection_keeps_the_reported_usage() {
    let projected = project(CHAT_COMPLETION.as_bytes()).expect("a chat completion projects");
    let usage = projected.get("usage").expect("a usage");
    assert_eq!(
        usage
            .get("prompt_tokens")
            .and_then(serde_json::Value::as_u64),
        Some(3)
    );
    assert_eq!(
        usage
            .get("completion_tokens")
            .and_then(serde_json::Value::as_u64),
        Some(2)
    );
    assert_eq!(
        usage
            .get("total_tokens")
            .and_then(serde_json::Value::as_u64),
        Some(5)
    );
}

#[test]
fn chat_reply_projection_answers_none_for_a_body_that_is_not_one() {
    assert!(project(b"{nope").is_none());
    assert!(project(b"[]").is_none());
    assert!(project(br#"{"object":"chat.completion"}"#).is_none());
}
