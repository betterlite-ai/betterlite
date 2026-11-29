#![cfg(test)]

use betterlite_models::controls::json_value::JsonValue;

use super::{Chunk, ThinkingKind};

#[test]
fn stream_maps_model_and_omits_null_finish() {
    let input = br#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#;
    let chunk = Chunk::parse(input, "group", false).unwrap().unwrap();
    assert_eq!(
        serde_json::to_string(&chunk).unwrap(),
        r#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"group","choices":[{"index":0,"delta":{"role":"assistant"}}]}"#
    );
}

#[test]
fn stream_maps_usage_and_can_suppress_it() {
    let input = br#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
    assert!(Chunk::parse(input, "group", false).unwrap().is_none());
    let chunk = Chunk::parse(input, "group", true).unwrap().unwrap();
    assert_eq!(
        serde_json::to_string(&chunk).unwrap(),
        r#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"group","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5,"completion_tokens_details":{"reasoning_tokens":0,"text_tokens":2}}}"#
    );
}

#[test]
fn stream_defaults_tool_arguments() {
    let input = br#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"t","type":"function","function":{"name":"f"}}]},"finish_reason":"tool_calls"}]}"#;
    let chunk = Chunk::parse(input, "", false).unwrap().unwrap();
    assert_eq!(chunk.model, "up");
    assert_eq!(
        serde_json::to_string(&chunk).unwrap(),
        r#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"t","type":"function","function":{"name":"f","arguments":""}}]},"finish_reason":"tool_calls"}]}"#
    );
}

#[test]
fn stream_rejects_invalid_json() {
    Chunk::parse(b"invalid", "group", false).unwrap_err();
}

#[test]
fn stream_suppresses_inline_usage() {
    let input = br#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{"index":0,"delta":{"content":"hi"}}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
    let chunk = Chunk::parse(input, "group", false).unwrap().unwrap();
    assert!(chunk.usage.is_none());
    assert_eq!(chunk.choices.len(), 1);
}

#[test]
fn stream_parses_reasoning_delta_fields() {
    let input = br#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{"index":0,"delta":{"reasoning_content":"thinking","thinking_blocks":[{"type":"thinking","thinking":"step","signature":"sig","cache_control":{"type":"ephemeral","ttl":"5m"}},{"type":"redacted_thinking","data":"cipher","cache_control":{"custom":true}}]}}]}"#;
    let chunk = Chunk::parse(input, "group", false).unwrap().unwrap();
    let delta = &chunk.choices.first().expect("the chunk has a choice").delta;
    assert_eq!(delta.reasoning_content.as_deref(), Some("thinking"));
    let blocks = delta
        .thinking_blocks
        .as_ref()
        .expect("the thinking blocks are kept");
    assert_eq!(blocks.len(), 2);
    let thinking = blocks.first().expect("the thinking block");
    assert_eq!(thinking.kind, ThinkingKind::Thinking);
    assert_eq!(thinking.thinking.as_deref(), Some("step"));
    assert_eq!(thinking.signature.as_deref(), Some("sig"));
    assert!(thinking.data.is_none());
    let control = thinking
        .cache_control
        .as_ref()
        .expect("the thinking block keeps its cache control");
    let ephemeral = JsonValue::Text("ephemeral".to_owned());
    assert_eq!(control.get("type"), Some(&ephemeral));
    assert_eq!(control.get("ttl"), Some(&JsonValue::Text("5m".to_owned())));
    let redacted = blocks.get(1).expect("the redacted block");
    assert_eq!(redacted.kind, ThinkingKind::RedactedThinking);
    assert_eq!(redacted.data.as_deref(), Some("cipher"));
    assert!(redacted.thinking.is_none());
    assert!(redacted.signature.is_none());
    let redacted_control = redacted
        .cache_control
        .as_ref()
        .expect("the redacted block keeps its cache control");
    assert_eq!(redacted_control.get("custom"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        serde_json::to_string(&chunk).unwrap(),
        r#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"group","choices":[{"index":0,"delta":{"reasoning_content":"thinking","thinking_blocks":[{"type":"thinking","thinking":"step","signature":"sig","cache_control":{"type":"ephemeral","ttl":"5m"}},{"type":"redacted_thinking","data":"cipher","cache_control":{"custom":true}}]}}]}"#
    );
    let unknown = br#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{"index":0,"delta":{"thinking_blocks":[{"type":"thinking","bogus":true}]}}]}"#;
    Chunk::parse(unknown, "group", false).unwrap_err();
}

// The generated-output members Delta lacks, deferred in docs/deviations/B311.yaml: LiteLLM forwards these chunks.
#[test]
fn stream_rejects_generated_content_members_outside_the_delta() {
    for delta in [
        r#"{"audio":{"id":"a"}}"#,
        r#"{"images":[{"url":"https://example.test/i.png"}]}"#,
        r#"{"annotations":[{"type":"url_citation"}]}"#,
        r#"{"reasoning_items":[{"type":"reasoning"}]}"#,
    ] {
        let input = format!(
            r#"{{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{{"index":0,"delta":{delta}}}]}}"#
        );
        let parsed = Chunk::parse(input.as_bytes(), "up", false);
        assert!(parsed.is_err(), "the delta {delta} must be rejected");
    }
}

#[test]
fn stream_preserves_logprobs() {
    let input = br#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{"index":0,"delta":{"content":"hi"},"logprobs":{"content":[{"token":"hi","logprob":-1,"bytes":[104,105],"top_logprobs":[{"token":"hi","logprob":-1}]}]}}]}"#;
    let chunk = Chunk::parse(input, "", false).unwrap().unwrap();
    assert_eq!(serde_json::to_vec(&chunk).unwrap(), input);
}
