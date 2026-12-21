#![cfg(test)]

use super::super::frames::projection::{UsageMode, frame, typed_frame};
use crate::stream_frames::StreamUsageState;
use betterlite_models::decisions::Json;
use rstest::rstest;

// A Bedrock chat summary reports null token details the typed reader cannot carry; the relayed usage omits them.
#[test]
fn totals_only_summary_omits_prompt_details() {
    let event = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"}}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4,"prompt_tokens_details":null,"completion_tokens_details":null}}"#;
    let chunk = frame(event.as_bytes(), "m", true, UsageMode::Grafted)
        .expect("chunk")
        .expect("chunk frame");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(text.contains(r#""prompt_tokens":3"#), "{text}");
    assert!(text.contains(r#""completion_tokens":1"#), "{text}");
    assert!(text.contains(r#""total_tokens":4"#), "{text}");
    let details = r#""completion_tokens_details":{"reasoning_tokens":0,"text_tokens":1}"#;
    assert!(text.contains(details), "{text}");
    assert!(!text.contains("prompt_tokens_details"), "{text}");
}

// The usage record keeps a nested cache creation breakdown the typed chunk reader rejects.
#[test]
fn nested_cache_creation_details_survive() {
    let event = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"}}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4,"prompt_tokens_details":{"cached_tokens":2,"cache_creation_token_details":{"ephemeral_5m_input_tokens":2}},"completion_tokens_details":null}}"#;
    let chunk = frame(event.as_bytes(), "m", true, UsageMode::Grafted)
        .expect("chunk")
        .expect("chunk frame");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(text.contains(r#""cached_tokens":2"#), "{text}");
    let nested = r#""cache_creation_token_details":{"ephemeral_5m_input_tokens":2}"#;
    assert!(text.contains(nested), "{text}");
    assert!(text.contains(r#""total_tokens":4"#), "{text}");
}

// A completion detail the provider reported stays as sent; the typed reader only fills it when it is absent.
#[test]
fn reported_completion_details_are_kept() {
    let event = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"}}],"usage":{"prompt_tokens":3,"completion_tokens":7,"total_tokens":10,"completion_tokens_details":{"reasoning_tokens":5,"text_tokens":2}}}"#;
    let chunk = frame(event.as_bytes(), "m", true, UsageMode::Grafted)
        .expect("chunk")
        .expect("chunk frame");
    let text = serde_json::to_string(&chunk).expect("json");
    let details = r#""completion_tokens_details":{"reasoning_tokens":5,"text_tokens":2}"#;
    assert!(text.contains(details), "{text}");
    assert!(!text.contains(r#""reasoning_tokens":0"#), "{text}");
}

// The Converse usage serializer reports every modality counter as null; the projected summary omits them as LiteLLM does.
#[rstest]
#[case::audio("audio_tokens")]
#[case::image("image_tokens")]
#[case::video("video_tokens")]
#[case::accepted_prediction("accepted_prediction_tokens")]
#[case::rejected_prediction("rejected_prediction_tokens")]
#[case::cache_creation_details("cache_creation_token_details")]
#[test]
fn null_detail_counters_leave_the_summary(#[case] absent: &str) {
    let event = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"}}],"usage":{"prompt_tokens":3,"completion_tokens":7,"total_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"prompt_tokens_details":{"audio_tokens":null,"cache_write_tokens":0,"cached_tokens":0,"text_tokens":3,"image_tokens":null,"video_tokens":null,"cache_creation_tokens":0,"cache_creation_token_details":null},"completion_tokens_details":{"accepted_prediction_tokens":null,"audio_tokens":null,"reasoning_tokens":null,"rejected_prediction_tokens":null,"text_tokens":7,"image_tokens":null,"video_tokens":null}}}"#;
    let chunk = frame(event.as_bytes(), "m", true, UsageMode::Grafted)
        .expect("chunk")
        .expect("chunk frame");
    let Json::Object(fields) = chunk else {
        panic!("chunk object");
    };
    let usage = fields.get("usage").expect("usage");
    let projected = serde_json::to_string(usage).expect("usage json");
    let actual: Json = serde_json::from_str(&projected).expect("usage");
    let expected: Json = serde_json::from_str(
        r#"{"prompt_tokens":3,"completion_tokens":7,"total_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"prompt_tokens_details":{"cached_tokens":0,"text_tokens":3,"cache_write_tokens":0,"cache_creation_tokens":0},"completion_tokens_details":{"text_tokens":7}}"#,
    )
    .expect("expected usage");
    assert_eq!(actual, expected);
    assert!(!projected.contains(absent), "{absent}: {projected}");
}

// Usage normalization resolves missing totals to zero; a cache counter the provider omitted stays absent.
#[test]
fn missing_totals_project_to_zero() {
    let event = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"}}],"usage":{}}"#;
    let chunk = frame(event.as_bytes(), "m", true, UsageMode::Grafted)
        .expect("chunk")
        .expect("chunk frame");
    let Json::Object(fields) = chunk else {
        panic!("chunk object");
    };
    let usage = fields.get("usage").expect("usage");
    let projected = serde_json::to_string(usage).expect("usage json");
    let actual: Json = serde_json::from_str(&projected).expect("usage");
    let expected: Json = serde_json::from_str(
        r#"{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0,"completion_tokens_details":{"reasoning_tokens":0,"text_tokens":0}}"#,
    )
    .expect("expected usage");
    assert_eq!(actual, expected);
}

// A runtime chat usage that reports only cached_tokens keeps both top-level cache counters absent, as LiteLLM's usage does.
#[test]
fn runtime_chat_usage_keeps_unreported_cache_counters_absent() {
    let event = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"}}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4,"prompt_tokens_details":{"cached_tokens":2}}}"#;
    let chunk = frame(event.as_bytes(), "m", true, UsageMode::Grafted)
        .expect("chunk")
        .expect("chunk frame");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(text.contains(r#""cached_tokens":2"#), "{text}");
    assert!(!text.contains("cache_creation_input_tokens"), "{text}");
    assert!(!text.contains("cache_read_input_tokens"), "{text}");
}

// The two top-level cache counters LiteLLM's streamed usage reports survive the graft with their values, not a zero default.
#[test]
fn cache_counters_survive_the_graft() {
    let event = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"}}],"usage":{"prompt_tokens":13,"completion_tokens":7,"total_tokens":20,"cache_creation_input_tokens":5,"cache_read_input_tokens":3,"prompt_tokens_details":{"cached_tokens":3,"text_tokens":5,"cache_write_tokens":5,"cache_creation_tokens":5},"completion_tokens_details":null}}"#;
    let chunk = frame(event.as_bytes(), "m", true, UsageMode::Grafted)
        .expect("chunk")
        .expect("chunk frame");
    let Json::Object(fields) = chunk else {
        panic!("chunk object");
    };
    let usage = fields.get("usage").expect("usage");
    let text = serde_json::to_string(usage).expect("usage json");
    assert!(
        text.contains(r#""cache_creation_input_tokens":5"#),
        "{text}"
    );
    assert!(text.contains(r#""cache_read_input_tokens":3"#), "{text}");
}

// A modality length LiteLLM reports as a number keeps every digit the provider sent; reading it as a float would round it.
#[test]
fn modality_lengths_keep_their_digits() {
    let event = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"}}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4,"prompt_tokens_details":{"video_length_seconds":12.345678901234567890123,"audio_length_seconds":0.5}}}"#;
    let chunk = frame(event.as_bytes(), "m", true, UsageMode::Grafted)
        .expect("chunk")
        .expect("chunk frame");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(
        text.contains(r#""video_length_seconds":12.345678901234567890123"#),
        "{text}"
    );
    assert!(text.contains(r#""audio_length_seconds":0.5"#), "{text}");
}

// The usage object leaves a Bedrock frame unless the client's stream_options asked for it.
#[test]
fn usage_is_omitted_unless_requested() {
    let event = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"}}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#;
    let chunk = frame(event.as_bytes(), "m", false, UsageMode::Grafted)
        .expect("chunk")
        .expect("chunk frame");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(text.contains("hi"), "{text}");
    assert!(!text.contains("usage"), "{text}");
}

// A wrapped provider's simple text stream gets the completion details LiteLLM's stream builder fills.
#[test]
fn typed_usage_with_choices_fills_completion_details() {
    let event = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":16,"completion_tokens":6,"total_tokens":22,"prompt_tokens_details":{"cached_tokens":4}}}"#;
    let chunk = frame(event.as_bytes(), "m", true, UsageMode::Typed)
        .expect("chunk")
        .expect("chunk frame");
    let Json::Object(fields) = chunk else {
        panic!("chunk object");
    };
    let usage = fields.get("usage").expect("usage");
    let projected = serde_json::to_string(usage).expect("usage json");
    let actual: Json = serde_json::from_str(&projected).expect("usage");
    let expected: Json = serde_json::from_str(
        r#"{"prompt_tokens":16,"completion_tokens":6,"total_tokens":22,"prompt_tokens_details":{"cached_tokens":4},"completion_tokens_details":{"reasoning_tokens":0,"text_tokens":6}}"#,
    )
    .expect("expected usage");
    assert_eq!(actual, expected);
}

// Completion details a provider supplied on a shaped usage chunk stay exactly as sent.
#[test]
fn typed_usage_with_supplied_details_keeps_them() {
    let event = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":4,"completion_tokens":5,"total_tokens":9,"completion_tokens_details":{"reasoning_tokens":3,"text_tokens":2}}}"#;
    let chunk = frame(event.as_bytes(), "m", true, UsageMode::Typed)
        .expect("chunk")
        .expect("chunk frame");
    let text = serde_json::to_string(&chunk).expect("json");
    let details = r#""completion_tokens_details":{"reasoning_tokens":3,"text_tokens":2}"#;
    assert!(text.contains(details), "{text}");
    assert!(!text.contains(r#""reasoning_tokens":0"#), "{text}");
}

// A usage-only upstream frame still gains the empty choice and completion details LiteLLM's stream builder fills.
#[test]
fn typed_usage_only_frame_gets_the_built_choice_and_details() {
    let event = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#;
    let chunk = frame(event.as_bytes(), "m", true, UsageMode::Typed)
        .expect("chunk")
        .expect("chunk frame");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(
        text.contains(r#""choices":[{"index":0,"delta":{}}]"#),
        "{text}"
    );
    let details = r#""completion_tokens_details":{"reasoning_tokens":0,"text_tokens":1}"#;
    assert!(text.contains(details), "{text}");
}

// A shaped usage chunk drops its usage unless the client asked for it.
#[test]
fn typed_usage_is_omitted_unless_requested() {
    let event = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":16,"completion_tokens":6,"total_tokens":22}}"#;
    let chunk = frame(event.as_bytes(), "m", false, UsageMode::Typed)
        .expect("chunk")
        .expect("chunk frame");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(
        text.contains(r#""choices":[{"index":0,"delta":{}}]"#),
        "{text}"
    );
    assert!(!text.contains("usage"), "{text}");
}

// A tool call makes the stream non-simple, so its closing usage omits completion details.
#[test]
fn typed_tool_stream_omits_completion_details() {
    let mut state = StreamUsageState::default();
    let call = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]}}]}"#;
    let first = typed_frame(call.as_bytes(), "m", true, &mut state)
        .expect("chunk")
        .expect("chunk frame");
    let first_text = serde_json::to_string(&first).expect("json");
    assert!(first_text.contains("lookup"), "{first_text}");
    let usage = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":16,"completion_tokens":6,"total_tokens":22}}"#;
    let chunk = typed_frame(usage.as_bytes(), "m", true, &mut state)
        .expect("chunk")
        .expect("chunk frame");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(text.contains(r#""total_tokens":22"#), "{text}");
    assert!(!text.contains("completion_tokens_details"), "{text}");
}

// Reasoning content makes the stream non-simple and its counted tokens fill the completion details.
#[test]
fn typed_reasoning_stream_counts_reasoning_tokens() {
    let mut state = StreamUsageState::default();
    let reasoning = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"reasoning_content":"hello"}}]}"#;
    let first = typed_frame(reasoning.as_bytes(), "m", true, &mut state)
        .expect("chunk")
        .expect("chunk frame");
    let first_text = serde_json::to_string(&first).expect("json");
    assert!(
        first_text.contains(r#""reasoning_content":"hello""#),
        "{first_text}"
    );
    let usage = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":4,"completion_tokens":5,"total_tokens":9}}"#;
    let chunk = typed_frame(usage.as_bytes(), "m", true, &mut state)
        .expect("chunk")
        .expect("chunk frame");
    let text = serde_json::to_string(&chunk).expect("json");
    let details = r#""completion_tokens_details":{"reasoning_tokens":1,"text_tokens":4}"#;
    assert!(text.contains(details), "{text}");
}

// Reasoning tokens cap at completion_tokens, so a longer reasoning text with completion_tokens 1 reports one reasoning token.
#[test]
fn typed_reasoning_stream_caps_reasoning_tokens() {
    let mut state = StreamUsageState::default();
    let reasoning = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"reasoning_content":"hello world"}}]}"#;
    let first = typed_frame(reasoning.as_bytes(), "m", true, &mut state)
        .expect("chunk")
        .expect("chunk frame");
    let first_text = serde_json::to_string(&first).expect("json");
    assert!(
        first_text.contains(r#""reasoning_content":"hello world""#),
        "{first_text}"
    );
    let usage = r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":4,"completion_tokens":1,"total_tokens":5}}"#;
    let chunk = typed_frame(usage.as_bytes(), "m", true, &mut state)
        .expect("chunk")
        .expect("chunk frame");
    let text = serde_json::to_string(&chunk).expect("json");
    let details = r#""completion_tokens_details":{"reasoning_tokens":1,"text_tokens":0}"#;
    assert!(text.contains(details), "{text}");
}

// Supplied completion details keep their text_tokens while a missing or null reasoning_tokens is filled from the stream.
#[rstest]
#[case::simple_only_text(
    r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hello"}}]}"#,
    r#"{"text_tokens":3}"#,
    r#""completion_tokens_details":{"reasoning_tokens":0,"text_tokens":3}"#
)]
#[case::simple_null_reasoning(
    r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hello"}}]}"#,
    r#"{"reasoning_tokens":null,"text_tokens":3}"#,
    r#""completion_tokens_details":{"reasoning_tokens":0,"text_tokens":3}"#
)]
#[case::reasoning_only_text(
    r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"reasoning_content":"hello"}}]}"#,
    r#"{"text_tokens":3}"#,
    r#""completion_tokens_details":{"reasoning_tokens":1,"text_tokens":3}"#
)]
#[case::reasoning_null_reasoning(
    r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"reasoning_content":"hello"}}]}"#,
    r#"{"reasoning_tokens":null,"text_tokens":3}"#,
    r#""completion_tokens_details":{"reasoning_tokens":1,"text_tokens":3}"#
)]
#[test]
fn typed_stream_fills_partial_completion_details(
    #[case] event: &str,
    #[case] supplied: &str,
    #[case] expected: &str,
) {
    let mut state = StreamUsageState::default();
    typed_frame(event.as_bytes(), "m", true, &mut state)
        .expect("chunk")
        .expect("chunk frame");
    let mut usage = String::from(
        r#"{"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":4,"completion_tokens":5,"total_tokens":9,"completion_tokens_details":"#,
    );
    usage.push_str(supplied);
    usage.push_str("}}");
    let chunk = typed_frame(usage.as_bytes(), "m", true, &mut state)
        .expect("chunk")
        .expect("chunk frame");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(text.contains(expected), "{supplied}: {text}");
}
