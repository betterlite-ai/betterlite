#![cfg(test)]

use betterlite_core::cost::recording::GenerateContentConversion as _;
use betterlite_models::decisions::Json;

use super::ChatUsageConversion;

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

#[test]
fn a_generate_content_body_converts_to_a_chat_usage() {
    let body = json(
        r#"{"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5}}"#,
    );
    let converted = ChatUsageConversion
        .convert(&body, "gemini-2.5-flash")
        .unwrap();
    let expected = json(
        r#"{"model":"gemini-2.5-flash","usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#,
    );
    assert_eq!(converted, expected);
}
