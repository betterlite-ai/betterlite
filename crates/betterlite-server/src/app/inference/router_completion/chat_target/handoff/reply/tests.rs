#![cfg(test)]

use betterlite_anthropic::response::wire::{ChatMessage, Choice};
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::{AnthropicReply, Json, anthropic_body};

#[rstest]
#[case::absent(None, "null")]
#[case::text(Some("hello"), r#""hello""#)]
fn logged_anthropic_reply_keeps_content_without_unset_optional_fields(
    #[case] content: Option<&str>,
    #[case] expected: &str,
) {
    let message = ChatMessage {
        content: content.map(str::to_owned),
        ..ChatMessage::default()
    };
    let reply = AnthropicReply {
        id: "c".to_owned(),
        object: "chat.completion".to_owned(),
        created: 7,
        model: "claude".to_owned(),
        system_fingerprint: None,
        choices: vec![Choice {
            message,
            ..Choice::default()
        }],
        usage: None,
    };
    let bytes = anthropic_body(&reply).unwrap();
    let body: JsonObject = serde_json::from_slice(&bytes).unwrap();
    let choices = format!(
        r#"[{{"index":0,"message":{{"role":"assistant","content":{expected}}},"finish_reason":"stop"}}]"#
    );
    assert_eq!(
        body["choices"],
        serde_json::from_str::<Json>(&choices).unwrap()
    );
    assert!(!body.contains_key("usage"));
    assert!(!body.contains_key("system_fingerprint"));
}
