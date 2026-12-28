#![cfg(test)]

mod call_failure_logging;
mod chat;
mod credential_identity_isolation;
mod drop_params;
mod embeddings;
mod experimental_handler;
mod explicit_param_before_config;
mod http_dispatch;
mod legacy_proxy_headers;
mod preview_metadata;
mod request_headers;
mod secret_safe_failure;
mod support;
mod system_messages_first;
mod text_chat_projection;
mod text_defaults;
mod unsupported_operation;

use std::fs;

use super::completion;
use crate::bedrock_dispatch::frames::projection::UsageMode;
use crate::stream_frames::reported_usage::Accumulator;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

#[derive(Clone, Copy)]
enum Family {
    Chat,
    Embeddings,
    ExplicitParamBeforeConfig,
    ExperimentalHandler,
    PreviewMetadata,
    Http,
    TextDefaults,
    TextChatProjection,
    CallFailureLogging,
    DeploymentAdditionalDropParams,
    OpenaiUnsupportedParam,
    OpenaiUnsupportedParamDropped,
    OpenaiAllowedParam,
}

// One row per openai-provider oracle case file, each driving the production dispatcher.
#[rstest]
#[case::chat_dispatch(Family::Chat)]
#[case::embeddings_dispatch(Family::Embeddings)]
#[case::explicit_param_before_config(Family::ExplicitParamBeforeConfig)]
#[case::experimental_handler(Family::ExperimentalHandler)]
#[case::preview_metadata(Family::PreviewMetadata)]
#[case::openai_provider_dispatch_http(Family::Http)]
#[case::text_defaults(Family::TextDefaults)]
#[case::text_chat_projection(Family::TextChatProjection)]
#[case::call_failure_logging(Family::CallFailureLogging)]
#[case::deployment_additional_drop_params(Family::DeploymentAdditionalDropParams)]
#[case::openai_unsupported_param(Family::OpenaiUnsupportedParam)]
#[case::openai_unsupported_param_dropped(Family::OpenaiUnsupportedParamDropped)]
#[case::openai_allowed_param(Family::OpenaiAllowedParam)]
#[tokio::test]
async fn openai_dispatch_cases(#[case] family: Family) {
    match family {
        Family::Chat => chat::check_all().await,
        Family::Embeddings => embeddings::check_all().await,
        Family::ExplicitParamBeforeConfig => explicit_param_before_config::check_all().await,
        Family::ExperimentalHandler => experimental_handler::check_all().await,
        Family::PreviewMetadata => preview_metadata::check_all().await,
        Family::Http => http_dispatch::check_all().await,
        Family::TextDefaults => text_defaults::check_all().await,
        Family::TextChatProjection => text_chat_projection::check_all().await,
        Family::CallFailureLogging => call_failure_logging::check_all().await,
        Family::DeploymentAdditionalDropParams => {
            drop_params::deployment_additional_drop_params().await;
        }
        Family::OpenaiUnsupportedParam => drop_params::openai_unsupported_param().await,
        Family::OpenaiUnsupportedParamDropped => {
            drop_params::openai_unsupported_param_dropped().await;
        }
        Family::OpenaiAllowedParam => drop_params::openai_allowed_param().await,
    }
}

const EARLY_COST: &[u8] = include_bytes!("../../fuzz/corpus/openai_chat_reply/early-cost");

#[test]
fn replays_the_openai_chat_reply_corpus() {
    let early = fs::read_dir("fuzz/corpus/openai_chat_reply")
        .unwrap()
        .map(|entry| fs::read(entry.unwrap().path()).unwrap())
        .inspect(|bytes| replay_seed(bytes))
        .filter(|bytes| bytes.as_slice() == EARLY_COST)
        .count();
    assert_eq!(early, 1);
}

fn replay_seed(bytes: &[u8]) {
    let _buffered = completion(bytes, Some("client"));
    let mut usage = Accumulator::default();
    let frames: Vec<_> = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| usage.push(line, "client", UsageMode::Typed))
        .collect();
    let closing = usage.finish();
    if bytes != EARLY_COST {
        return;
    }
    let visible: Vec<_> = frames
        .into_iter()
        .map(|frame| frame.unwrap().unwrap())
        .collect();
    assert_eq!(visible.len(), 2);
    let text = serde_json::to_string(&visible).unwrap();
    assert!(text.contains("A fig."));
    assert!(text.contains(r#""finish_reason":"stop""#));
    assert!(!text.contains("usage"));
    let expected: JsonObject = serde_json::from_str(r#"{
                "id":"chat-one","model":"client","object":"chat.completion.chunk","created":1,
                "choices":[{"index":0,"delta":{}}],
                "usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7,
                         "cost":0.00250000000000000001,"completion_tokens_details":{"reasoning_tokens":0,"text_tokens":2}}
            }"#).unwrap();
    assert_eq!(closing.unwrap(), Some(expected));
    assert!(usage.finish().unwrap().is_none());
}

fn event(choices: &str, usage: &str) -> String {
    format!(
        r#"{{"id":"c","model":"up","object":"chat.completion.chunk","created":7,"choices":{choices},"usage":{usage}}}"#
    )
}

#[rstest]
#[case::counts(UsageMode::Typed, r#"{"completion_tokens":6}"#, "0.0125", 6)]
#[case::null(
    UsageMode::Grafted,
    r#"{"cost":null,"completion_tokens":4}"#,
    "0.0125",
    4
)]
#[case::empty(UsageMode::Typed, "{}", "0.0125", 2)]
#[case::zero(UsageMode::Typed, r#"{"cost":0}"#, "0", 2)]
#[case::replaced(UsageMode::Grafted, r#"{"cost":0.75}"#, "0.75", 2)]
fn reports_after_stop_update_cost_and_counts_independently(
    #[case] mode: UsageMode,
    #[case] late: &str,
    #[case] price: &str,
    #[case] completion_tokens: u32,
) {
    let mut usage = Accumulator::default();
    let stop = event(
        r#"[{"index":0,"delta":{},"finish_reason":"length"}]"#,
        r#"{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7,"cost":0.0125,"prompt_tokens_details":{"cached_tokens":3}}"#,
    );
    let frame = usage
        .push(stop.as_bytes(), "client", mode)
        .unwrap()
        .unwrap();
    let text = serde_json::to_string(&frame).unwrap();
    assert!(text.contains(r#""finish_reason":"length""#));
    assert!(!text.contains("usage"));
    let update = event(r#"[{"index":0,"delta":{"content":""}}]"#, late);
    assert!(
        usage
            .push(update.as_bytes(), "client", mode)
            .unwrap()
            .is_none()
    );
    let last = event(
        "[]",
        r#"{"prompt_tokens":8,"completion_tokens":0,"total_tokens":8}"#,
    );
    assert!(
        usage
            .push(last.as_bytes(), "client", mode)
            .unwrap()
            .is_none()
    );
    let closing = usage.finish().unwrap().unwrap();
    let total = completion_tokens.saturating_add(8);
    let expected: JsonObject = serde_json::from_str(&format!(r#"{{
        "id":"c","object":"chat.completion.chunk","created":7,"model":"client",
        "choices":[{{"index":0,"delta":{{}}}}],
        "usage":{{"cost":{price},"prompt_tokens":8,"completion_tokens":{completion_tokens},"total_tokens":{total},
            "prompt_tokens_details":{{"cached_tokens":3}},
            "completion_tokens_details":{{"reasoning_tokens":0,"text_tokens":{completion_tokens}}}}}
    }}"#)).unwrap();
    assert_eq!(closing, expected);
}

#[rstest]
#[case::empty("{}")]
#[case::null_cost(r#"{"cost":null}"#)]
fn empty_usage_does_not_invent_a_price(#[case] report: &str) {
    let mut usage = Accumulator::default();
    let frame = event("[]", report);
    assert!(
        usage
            .push(frame.as_bytes(), "", UsageMode::Typed)
            .unwrap()
            .is_none()
    );
    let closed = serde_json::to_string(&usage.finish().unwrap().unwrap()).unwrap();
    assert!(closed.contains(r#""total_tokens":0"#));
    assert!(closed.contains(r#""model":"up""#));
    assert!(!closed.contains("cost"));
}

#[test]
fn details_use_the_whole_stream_and_preserve_extensions() {
    let mut usage = Accumulator::default();
    let first = event(
        r#"[{"index":0,"delta":{"content":" "}},{"index":1,"delta":{"provider_specific_fields":{"citations":["a"]}}}]"#,
        r#"{"prompt_tokens":3,"completion_tokens":5,"total_tokens":8,"cost":0}"#,
    );
    let frame = usage
        .push(first.as_bytes(), "m", UsageMode::Typed)
        .unwrap()
        .unwrap();
    let text = serde_json::to_string(&frame).unwrap();
    assert!(text.contains("citations"));
    let reasoning = event(
        r#"[{"index":0,"delta":{"reasoning_content":"hello"}}]"#,
        "null",
    );
    usage
        .push(reasoning.as_bytes(), "m", UsageMode::Typed)
        .unwrap()
        .unwrap();
    let closing = serde_json::to_string(&usage.finish().unwrap().unwrap()).unwrap();
    assert!(closing.contains(r#""reasoning_tokens":1"#), "{closing}");
    assert!(closing.contains(r#""text_tokens":4"#));
    assert!(!closing.contains("citations"));
}

#[test]
fn grafted_usage_preserves_nested_cache_details() {
    let mut usage = Accumulator::default();
    let first = event(
        "[]",
        r#"{"prompt_tokens":4,"cache_read_input_tokens":3,"cost":0.5,
        "prompt_tokens_details":{"cached_tokens_details":{"audio_tokens":2},"audio_length_seconds":0.1234567890123456789}}"#,
    );
    let last = event(
        "[]",
        r#"{"completion_tokens":6,"cache_read_input_tokens":0,"completion_tokens_details":{"text_tokens":5}}"#,
    );
    assert!(
        usage
            .push(first.as_bytes(), "m", UsageMode::Grafted)
            .unwrap()
            .is_none()
    );
    assert!(
        usage
            .push(last.as_bytes(), "m", UsageMode::Grafted)
            .unwrap()
            .is_none()
    );
    let closing = serde_json::to_string(&usage.finish().unwrap().unwrap()).unwrap();
    assert!(closing.contains(r#""cached_tokens_details":{"audio_tokens":2}"#));
    assert!(
        closing.contains(r#""audio_length_seconds":0.1234567890123456789"#),
        "{closing}"
    );
    assert!(closing.contains(r#""cache_read_input_tokens":3"#));
    assert!(closing.contains(r#""completion_tokens_details":{"text_tokens":5}"#));
    assert!(closing.contains(r#""cost":0.5"#));
}

#[test]
fn later_counts_keep_provider_fields_and_cache_breakdown() {
    let mut usage = Accumulator::default();
    let first = event(
        "[]",
        r#"{"cost":0.5,"prompt_tokens":4,"cache_creation_input_tokens":3,
        "inference_geo":"us","prompt_tokens_details":{"cache_creation_token_details":{"ephemeral_5m_input_tokens":3},
        "web_search_requests":2,"google_maps_grounding_requests":1}}"#,
    );
    let next = event(
        "[]",
        r#"{"prompt_tokens":null,"completion_tokens":2,"total_tokens":null,"prompt_tokens_details":{"cache_write_tokens":3}}"#,
    );
    assert!(
        usage
            .push(first.as_bytes(), "m", UsageMode::Grafted)
            .unwrap()
            .is_none()
    );
    assert!(
        usage
            .push(next.as_bytes(), "m", UsageMode::Grafted)
            .unwrap()
            .is_none()
    );
    let expected:JsonObject = serde_json::from_str(r#"{
        "id":"c","object":"chat.completion.chunk","created":7,"model":"m","choices":[{"index":0,"delta":{}}],
        "usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6,"cost":0.5,
        "inference_geo":"us","cache_creation_input_tokens":3,"completion_tokens_details":{"reasoning_tokens":0,"text_tokens":2},
        "prompt_tokens_details":{"cache_write_tokens":3,"cache_creation_tokens":3,
        "cache_creation_token_details":{"ephemeral_5m_input_tokens":3},"web_search_requests":2,"google_maps_grounding_requests":1}}
    }"#).unwrap();
    assert_eq!(usage.finish().unwrap(), Some(expected));
}

#[rstest]
#[case::space(r#"{"content":" "}"#)]
#[case::role(r#"{"role":"assistant"}"#)]
#[case::refusal(r#"{"refusal":"denied"}"#)]
#[case::reasoning(r#"{"reasoning_content":"why"}"#)]
#[case::tools(r#"{"tool_calls":[{"index":0,"id":"tool"}]}"#)]
#[case::function(r#"{"function_call":{"arguments":"args"}}"#)]
#[case::thinking(r#"{"thinking_blocks":[{"type":"thinking","thinking":"why"}]}"#)]
#[case::extension(r#"{"provider_specific_fields":{"citations":["a"]}}"#)]
fn only_usage_leaves_a_meaningful_delta(#[case] delta: &str) {
    let mut usage = Accumulator::default();
    let choices = format!(r#"[{{"index":0,"delta":{delta}}}]"#);
    let priced = event(&choices, r#"{"cost":1}"#);
    let visible = usage
        .push(priced.as_bytes(), "up", UsageMode::Typed)
        .unwrap()
        .unwrap();
    let expected: JsonObject = serde_json::from_str(&format!(
        r#"{{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":{choices}}}"#
    )).unwrap();
    assert_eq!(visible, expected);
}

#[test]
fn logprobs_keep_an_otherwise_empty_delta_visible() {
    let mut usage = Accumulator::default();
    let priced = event(
        r#"[{"index":0,"delta":{},"logprobs":{"content":[]}}]"#,
        r#"{"cost":0}"#,
    );
    let frame = usage
        .push(priced.as_bytes(), "up", UsageMode::Typed)
        .unwrap()
        .unwrap();
    let text = serde_json::to_string(&frame).unwrap();
    assert!(text.contains("logprobs"));
    assert!(!text.contains("usage"));
}

#[test]
fn no_supplied_usage_leaves_no_report_to_log() {
    let mut usage = Accumulator::default();
    let chunk = event(r#"[{"index":0,"delta":{"content":"hi"}}]"#, "null");
    usage
        .push(chunk.as_bytes(), "up", UsageMode::Typed)
        .unwrap()
        .unwrap();
    assert!(usage.finish().unwrap().is_none());
}
