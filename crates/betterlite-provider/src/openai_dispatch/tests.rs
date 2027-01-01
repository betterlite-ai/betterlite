#![cfg(test)]

#[path = "../../fuzz/fuzz_targets/openai_chat_reply/replay.rs"]
mod replay;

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

use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{fs, io, iter};

use super::completion;
use crate::bedrock_dispatch::frames::projection::{UsageMode, delta_fields};
use crate::operation::ChatCompletion;
use crate::stream_frames::frames as provider_frames;
use crate::stream_frames::reported_usage::closing::ClosingError;
use crate::stream_frames::reported_usage::{Accumulator, reported_totals};
use async_trait::async_trait;
use betterlite_http::error::HttpError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::Provider;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::stream_usage_assembly::{UsageAssemblyError, UsageTokenCounter};
use betterlite_streaming::streamed_response_assembly::AssemblyError;
use betterlite_streaming::streamed_response_assembly::records::Chunk as StreamRecord;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::Message;
use futures_util::stream;
use futures_util::{FutureExt as _, StreamExt as _};
use rstest::rstest;
use rust_decimal::Decimal;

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
    let (visible, closing) = replay::run(bytes);
    if bytes != EARLY_COST {
        return;
    }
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
    assert_eq!(closing, Some(expected));
}

fn finished(usage: &mut Accumulator) -> Vec<JsonObject> {
    let counter = CollectedCounter::bundled().unwrap();
    usage.finish(&counter).now_or_never().unwrap().unwrap()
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
#[case::breakdown(
    UsageMode::Typed,
    r#"{"cost":{"total_cost":0.33},"completion_tokens":4}"#,
    "0.33",
    4
)]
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
        .0
        .unwrap();
    let text = serde_json::to_string(&frame).unwrap();
    assert!(text.contains(r#""finish_reason":"length""#));
    assert!(!text.contains("usage"));
    let update = event(r#"[{"index":0,"delta":{"content":""}}]"#, late);
    let (updated, _) = usage.push(update.as_bytes(), "client", mode).unwrap();
    assert!(updated.is_none());
    let last = event(
        "[]",
        r#"{"prompt_tokens":8,"completion_tokens":0,"total_tokens":8}"#,
    );
    let (counts, _) = usage.push(last.as_bytes(), "client", mode).unwrap();
    assert!(counts.is_none());
    let closing = finished(&mut usage).pop().unwrap();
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

#[test]
fn reported_totals_reads_breakdown_price() {
    let record: StreamRecord = serde_json::from_str(
        r#"{"id":"c","created":7,"model":"m","usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3,"cost":{"total_cost":0.25}}}"#,
    )
    .unwrap();
    let usage = reported_totals(&[record]).unwrap();
    assert_eq!(usage.cost, Some(Decimal::new(25, 2)));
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
            .0
            .is_none()
    );
    let closed = serde_json::to_string(&finished(&mut usage).pop().unwrap()).unwrap();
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
        .0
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
        .0
        .unwrap();
    let closing = serde_json::to_string(&finished(&mut usage).pop().unwrap()).unwrap();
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
        r#"{"completion_tokens":6,"completion_tokens_details":{"text_tokens":5}}"#,
    );
    assert!(
        usage
            .push(first.as_bytes(), "m", UsageMode::Grafted)
            .unwrap()
            .0
            .is_none()
    );
    assert!(
        usage
            .push(last.as_bytes(), "m", UsageMode::Grafted)
            .unwrap()
            .0
            .is_none()
    );
    let closing = serde_json::to_string(&finished(&mut usage).pop().unwrap()).unwrap();
    assert!(closing.contains(r#""cached_tokens_details":{"audio_tokens":2}"#));
    assert!(
        closing.contains(r#""audio_length_seconds":0.1234567890123456789"#),
        "{closing}"
    );
    assert!(closing.contains(r#""cache_read_input_tokens":3"#));
    assert!(
        closing.contains(r#""completion_tokens_details":{"reasoning_tokens":0,"text_tokens":5}"#)
    );
    assert!(closing.contains(r#""cost":0.5"#));
}

#[test]
fn replacing_prompt_details_drops_earlier_modalities() {
    let mut usage = Accumulator::default();
    let early = event(
        "[]",
        r#"{"prompt_tokens":4,"prompt_tokens_details":{"audio_tokens":2,"web_search_requests":1}}"#,
    );
    let late = event(
        "[]",
        r#"{"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":3}}"#,
    );
    assert!(
        usage
            .push(early.as_bytes(), "up", UsageMode::Typed)
            .unwrap()
            .0
            .is_none()
    );
    assert!(
        usage
            .push(late.as_bytes(), "up", UsageMode::Typed)
            .unwrap()
            .0
            .is_none()
    );
    let closing = serde_json::to_value(finished(&mut usage).pop().unwrap()).unwrap();
    let details = closing.pointer("/usage/prompt_tokens_details").unwrap();
    assert_eq!(details.get("cached_tokens").unwrap(), 3_i64);
    assert_eq!(details.get("web_search_requests").unwrap(), 1_i64);
    assert!(details.get("audio_tokens").is_none());
}

struct NoEstimates;

#[async_trait]
impl UsageTokenCounter for NoEstimates {
    async fn count_text(&self, _: &str) -> Result<i64, CountError> {
        panic!("unexpected reasoning count")
    }

    async fn count_response_text(&self, _: &str, _: &str) -> Result<i64, CountError> {
        panic!("unexpected completion count")
    }

    async fn count_messages(&self, _: &str, _: Option<&[Message]>) -> Result<i64, CountError> {
        panic!("unexpected prompt count")
    }
}

#[tokio::test]
async fn supplied_counts_skip_estimation() {
    let mut usage = Accumulator::default();
    let report = event(
        "[]",
        r#"{"prompt_tokens":4,"completion_tokens":3,"cost":0.2}"#,
    );
    assert!(
        usage
            .push(report.as_bytes(), "up", UsageMode::Typed)
            .unwrap()
            .0
            .is_none()
    );
    let frames = usage.finish(&NoEstimates).await.unwrap();
    let billed = serde_json::to_value(frames.last().unwrap()).unwrap();
    assert_eq!(billed.pointer("/usage/total_tokens").unwrap(), 7_i64);
    assert_eq!(billed.pointer("/usage/cost").unwrap().to_string(), "0.2");
}

struct FailingReasoning(AtomicBool);

#[async_trait]
impl UsageTokenCounter for FailingReasoning {
    async fn count_text(&self, _: &str) -> Result<i64, CountError> {
        self.0.store(true, Ordering::Relaxed);
        Err(CountError::MissingInput)
    }

    async fn count_response_text(&self, model: &str, text: &str) -> Result<i64, CountError> {
        NoEstimates.count_response_text(model, text).await
    }

    async fn count_messages(
        &self,
        model: &str,
        messages: Option<&[Message]>,
    ) -> Result<i64, CountError> {
        NoEstimates.count_messages(model, messages).await
    }
}

#[tokio::test]
async fn priced_reasoning_recovers_from_token_counter_failure() {
    let mut usage = Accumulator::default();
    let reasoning = event(
        r#"[{"index":0,"delta":{"reasoning_content":"think"}}]"#,
        r#"{"prompt_tokens":4,"completion_tokens":3,"cost":0.2}"#,
    );
    let visible = usage
        .push(reasoning.as_bytes(), "up", UsageMode::Typed)
        .unwrap();
    visible.0.unwrap();
    let stop = event(STOP_CHOICE, "null");
    usage.push(stop.as_bytes(), "up", UsageMode::Typed).unwrap();
    let counter = FailingReasoning(AtomicBool::new(false));
    let closing = usage.finish(&counter).await.unwrap();
    assert!(counter.0.load(Ordering::Relaxed));
    let body = serde_json::to_value(closing.last().unwrap()).unwrap();
    assert_eq!(body.pointer("/usage/total_tokens").unwrap(), 7_i64);
    assert_eq!(
        body.pointer("/usage/cost")
            .unwrap()
            .as_number()
            .unwrap()
            .to_string(),
        "0.2"
    );
}

#[tokio::test]
async fn malformed_tool_usage_retains_its_typed_cause() {
    let mut usage = Accumulator::default();
    let report = event("[]", r#"{"server_tool_use":"bad"}"#);
    assert!(
        usage
            .push(report.as_bytes(), "up", UsageMode::Typed)
            .unwrap()
            .0
            .is_none()
    );
    let result = usage.finish(&NoEstimates).await;
    assert!(matches!(
        result,
        Err(ClosingError::Assembly(AssemblyError::Usage(
            UsageAssemblyError::ServerToolUse { .. }
        )))
    ));
}

#[test]
fn later_counts_keep_provider_fields_and_cache_breakdown() {
    let mut usage = Accumulator::default();
    let first = event(
        "[]",
        r#"{"cost":0.5,"prompt_tokens":4,"cache_creation_input_tokens":3,
        "inference_geo":"us","server_tool_use":{"web_search_requests":2},"prompt_tokens_details":{"cache_creation_token_details":{"ephemeral_5m_input_tokens":3},
        "web_search_requests":2,"google_maps_grounding_requests":1}}"#,
    );
    let next = event(
        "[]",
        r#"{"prompt_tokens":null,"completion_tokens":2,"total_tokens":null,"speed":"fast","prompt_tokens_details":{"cache_write_tokens":3}}"#,
    );
    assert!(
        usage
            .push(first.as_bytes(), "m", UsageMode::Grafted)
            .unwrap()
            .0
            .is_none()
    );
    assert!(
        usage
            .push(next.as_bytes(), "m", UsageMode::Grafted)
            .unwrap()
            .0
            .is_none()
    );
    let expected:JsonObject = serde_json::from_str(r#"{
        "id":"c","object":"chat.completion.chunk","created":7,"model":"m","choices":[{"index":0,"delta":{}}],
        "usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6,"cost":0.5,
        "inference_geo":"us","server_tool_use":{"web_search_requests":2},"speed":"fast","cache_creation_input_tokens":3,"completion_tokens_details":{"reasoning_tokens":0,"text_tokens":2},
        "prompt_tokens_details":{"cache_write_tokens":3,"cache_creation_tokens":3,
        "cache_creation_token_details":{"ephemeral_5m_input_tokens":3},"web_search_requests":2,"google_maps_grounding_requests":1}}
    }"#).unwrap();
    assert_eq!(finished(&mut usage).pop().unwrap(), expected);
}

#[rstest]
#[case::audio(r#"{"audio":{"id":"a","data":"AAAA"}}"#)]
#[case::image(r#"{"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}"#)]
#[case::items(r#"{"reasoning_items":[{"type":"reasoning","id":"r"}]}"#)]
#[case::annotation(r#"{"annotations":[{"type":"url_citation","url_citation":{"url":"https://example.org","title":"a","start_index":0,"end_index":1}}]}"#)]
#[case::space(r#"{"content":" "}"#)]
#[case::role(r#"{"role":"assistant"}"#)]
#[case::refusal(r#"{"refusal":"denied"}"#)]
#[case::reasoning(r#"{"reasoning_content":"why"}"#)]
#[case::tools(r#"{"tool_calls":[{"index":0,"id":"tool","type":"function","function":{"name":"draw","arguments":"{}"}}]}"#)]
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
        .0
        .unwrap();
    let mut expected: JsonObject = serde_json::from_str(&format!(
        r#"{{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":{choices}}}"#
    )).unwrap();
    let Some(Json::List(sent)) = expected.get_mut("choices") else {
        panic!("the expected frame has no choices");
    };
    let opening = sent.first_mut().and_then(delta_fields).unwrap();
    opening.insert("role".to_owned(), Json::Text("assistant".to_owned()));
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
        .0
        .unwrap();
    let text = serde_json::to_string(&frame).unwrap();
    assert!(text.contains("logprobs"));
    assert!(!text.contains("usage"));
}

#[test]
fn unpriced_content_still_has_estimated_usage() {
    let mut usage = Accumulator::default();
    let chunk = event(r#"[{"index":0,"delta":{"content":"hi"}}]"#, "null");
    usage
        .push(chunk.as_bytes(), "up", UsageMode::Typed)
        .unwrap()
        .0
        .unwrap();
    let estimated = serde_json::to_value(finished(&mut usage).pop().unwrap()).unwrap();
    assert_eq!(
        estimated.pointer("/usage/completion_tokens").unwrap(),
        1_i64
    );
    assert!(estimated.pointer("/usage/cost").is_none());
    assert!(finished(&mut usage).is_empty());
}

const STOP_CHOICE: &str = r#"[{"index":0,"delta":{},"finish_reason":"stop"}]"#;

fn push_unpriced(usage: &mut Accumulator, choices: &str) -> Option<JsonObject> {
    let data = event(choices, "null");
    let (client, private) = usage.push(data.as_bytes(), "up", UsageMode::Typed).unwrap();
    assert_eq!(client, private);
    client
}

#[test]
fn latest_finish_reason_wins() {
    let mut usage = Accumulator::default();
    let first = r#"[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]"#;
    let next = r#"[{"index":0,"delta":{"content":"!"},"finish_reason":"length"}]"#;
    let opening = push_unpriced(&mut usage, first).unwrap();
    let continued = push_unpriced(&mut usage, next).unwrap();
    let tail = push_unpriced(&mut usage, r#"[{"index":0,"delta":{"content":"more"}}]"#).unwrap();
    let content = serde_json::to_string(&[opening, continued, tail]).unwrap();
    assert!(!content.contains("finish_reason"));
    let frames = finished(&mut usage);
    assert_eq!(frames.len(), 2);
    let stop = serde_json::to_value(&frames[0]).unwrap();
    assert_eq!(stop["choices"][0]["finish_reason"], "length");
}

#[test]
fn hides_repeated_role_after_stop() {
    let mut usage = Accumulator::default();
    let role = r#"[{"index":0,"delta":{"role":"assistant"}}]"#;
    push_unpriced(&mut usage, role).unwrap();
    push_unpriced(&mut usage, STOP_CHOICE).unwrap();
    assert_eq!(push_unpriced(&mut usage, role), None);
    assert_eq!(finished(&mut usage).len(), 1);
}

#[test]
fn one_stop_across_choices() {
    let mut usage = Accumulator::default();
    let second = r#"[{"index":1,"delta":{},"finish_reason":"length"}]"#;
    push_unpriced(&mut usage, STOP_CHOICE).unwrap();
    assert_eq!(push_unpriced(&mut usage, second), None);
    let closing = finished(&mut usage);
    assert_eq!(closing.len(), 1);
    assert!(closing[0].contains_key("usage"));
}

#[test]
fn late_text_reaches_the_client_and_usage_after_another_choice_stops() {
    let mut usage = Accumulator::default();
    let role = r#"[{"index":0,"delta":{"role":"assistant"}}]"#;
    push_unpriced(&mut usage, role).unwrap();
    let second = r#"[{"index":1,"delta":{"role":"assistant","content":"late text"}}]"#;
    let stop = serde_json::to_value(push_unpriced(&mut usage, STOP_CHOICE).unwrap()).unwrap();
    assert_eq!(stop["choices"][0]["finish_reason"], "stop");
    let visible = serde_json::to_value(push_unpriced(&mut usage, second).unwrap()).unwrap();
    assert_eq!(visible["choices"][0]["index"], 1_i64);
    assert_eq!(visible["choices"][0]["delta"]["content"], "late text");
    assert!(visible.pointer("/choices/0/delta/role").is_none());
    let tail = r#"[{"index":0,"delta":{"content":"!"}}]"#;
    let continued = serde_json::to_value(push_unpriced(&mut usage, tail).unwrap()).unwrap();
    assert_eq!(continued["choices"][0]["delta"]["content"], "!");
    assert_eq!(push_unpriced(&mut usage, STOP_CHOICE), None);
    let frames = finished(&mut usage);
    assert_eq!(frames.len(), 1);
    let closing = serde_json::to_value(&frames[0]).unwrap();
    assert_eq!(closing["usage"]["completion_tokens"], 3_i64);
}

#[test]
fn latest_metadata_and_report_survive_a_repeated_stop() {
    let mut usage = Accumulator::default();
    let first = event(
        r#"[{"index":0,"delta":{"content":"hi"}}]"#,
        r#"{"cost":0.1}"#,
    )
    .replace(
        r#""created":7"#,
        r#""created":7,"service_tier":"default","system_fingerprint":"old""#,
    );
    let stop = event(STOP_CHOICE, "null").replace(
        r#""created":7"#,
        r#""created":7,"service_tier":"priority","system_fingerprint":"new""#,
    );
    let late = event(STOP_CHOICE, r#"{"cost":0.25}"#);
    let mut push = |data: &str| usage.push(data.as_bytes(), "up", UsageMode::Typed).unwrap();
    push(&first).0.unwrap();
    push(&stop).0.unwrap();
    let empty = event("[]", "null").replace(
        r#""created":7"#,
        r#""created":7,"service_tier":"default","system_fingerprint":"ignored""#,
    );
    assert_eq!(push(&empty), (None, None));
    assert!(push(&late).0.is_none());
    let closing = serde_json::to_value(finished(&mut usage).pop().unwrap()).unwrap();
    assert_eq!(closing.pointer("/usage/cost").unwrap().to_string(), "0.25");
    assert_eq!(closing.get("service_tier").unwrap(), "priority");
    assert!(closing.get("system_fingerprint").is_none());
}

#[test]
fn report_supplies_reasoning_and_cache_details() {
    let mut usage = Accumulator::default();
    let report = event(
        "[]",
        r#"{"completion_tokens":2,"reasoning_tokens":1,"cache_read_input_tokens":2}"#,
    );
    assert!(
        usage
            .push(report.as_bytes(), "up", UsageMode::Typed)
            .unwrap()
            .0
            .is_none()
    );
    let closing = serde_json::to_value(finished(&mut usage).pop().unwrap()).unwrap();
    assert_eq!(
        closing
            .pointer("/usage/completion_tokens_details/reasoning_tokens")
            .unwrap(),
        1_i64
    );
    assert_eq!(
        closing
            .pointer("/usage/completion_tokens_details/text_tokens")
            .unwrap(),
        1_i64
    );
    assert_eq!(
        closing
            .pointer("/usage/prompt_tokens_details/cached_tokens")
            .unwrap(),
        2_i64
    );
}

#[rstest]
#[case::reasoning(r#"{"reasoning_content":"hello"}"#, Some(1))]
#[case::tools(r#"{"tool_calls":[{"id":"call","index":0,"type":"function","function":{"name":"draw","arguments":"{}"}}]}"#, None)]
fn grafted_details_observe_the_delta(#[case] delta: &str, #[case] expected: Option<i64>) {
    let mut usage = Accumulator::default();
    let choices = format!(r#"[{{"index":0,"delta":{delta}}}]"#);
    let first = event(&choices, "null");
    let report = event("[]", r#"{"completion_tokens":2,"cost":0.3}"#);
    usage
        .push(first.as_bytes(), "up", UsageMode::Grafted)
        .unwrap()
        .0
        .unwrap();
    assert!(
        usage
            .push(report.as_bytes(), "up", UsageMode::Grafted)
            .unwrap()
            .0
            .is_none()
    );
    let closing = serde_json::to_value(finished(&mut usage).pop().unwrap()).unwrap();
    let details = closing.pointer("/usage/completion_tokens_details");
    assert_eq!(
        details.map(|values| values.get("reasoning_tokens").unwrap().as_i64().unwrap()),
        expected
    );
}

#[test]
fn reasoning_is_bounded_across_individually_valid_events() {
    let mut usage = Accumulator::default();
    let template = event(r#"[{"index":0,"delta":{"reasoning_content":""}}]"#, "null");
    let content = "x".repeat(0x0001_0000 - template.len());
    let chunk = template.replace(
        r#""reasoning_content":"""#,
        &format!(r#""reasoning_content":"{content}""#),
    );
    let accepted = (0_usize..256)
        .filter_map(|_| {
            usage
                .push(chunk.as_bytes(), "up", UsageMode::Typed)
                .unwrap()
                .0
        })
        .count();
    assert_eq!(accepted, 256);
    usage
        .push(chunk.as_bytes(), "up", UsageMode::Typed)
        .unwrap_err();
}

#[test]
fn configured_body_limit_counts_successive_events() {
    let first = event(r#"[{"index":0,"delta":{"content":"paid"}}]"#, "null");
    let second = event(r#"[{"index":0,"delta":{"content":"more text"}}]"#, "null");
    let limit = first.len().checked_add(second.len()).unwrap();
    let mut usage = Accumulator::new(true, &None::<()>, None, limit, None);
    usage
        .push(first.as_bytes(), "up", UsageMode::Typed)
        .unwrap();
    usage
        .push(second.as_bytes(), "up", UsageMode::Typed)
        .unwrap();
    usage
        .push(first.as_bytes(), "up", UsageMode::Typed)
        .unwrap_err();
}

#[rstest]
#[case::openai(Provider::OpenAi { model: "gpt-3.5-turbo".to_owned() }, "gpt-3.5-turbo")]
#[case::azure(Provider::Unsupported { model: "azure/production".to_owned() }, "up")]
#[case::invoke(Provider::Unsupported { model: "bedrock/invoke/amazon.titan-text-lite-v1".to_owned() }, "amazon.titan-text-lite-v1")]
#[case::chat_completions(Provider::Unsupported { model: "bedrock/chat_completions/test".to_owned() }, "test")]
#[case::converse(Provider::Unsupported { model: "bedrock/converse/anthropic.claude-3-sonnet-20240229-v1:0".to_owned() }, "anthropic.claude-3-sonnet-20240229-v1:0")]
fn private_usage_keeps_the_assembly_model(#[case] provider: Provider, #[case] expected: &str) {
    let mut usage = Accumulator::new(true, &None::<()>, None, 0x1_0000, Some(provider));
    let report = event("[]", r#"{"cost":0.01}"#)
        .replace(r#""created":7"#, r#""created":7,"service_tier":"priority""#);
    let (visible, held) = usage.push(report.as_bytes(), "", UsageMode::Typed).unwrap();
    assert!(visible.is_none());
    let private = serde_json::to_value(held.unwrap()).unwrap();
    assert_eq!(private["model"], expected);
    assert!(private.get("service_tier").is_none());
    assert_eq!(private.pointer("/usage/cost").unwrap().to_string(), "0.01");
}

#[rstest]
#[case::zero(0, false)]
#[case::negative(-1,false)]
#[case::positive(1, true)]
fn only_positive_header_prices_are_stamped(#[case] cost: i64, #[case] expected: bool) {
    let mut usage = Accumulator::new(
        true,
        &["message"],
        Some(Decimal::from(cost)),
        0x1_0000,
        None,
    );
    let stop = event(r#"[{"index":0,"delta":{},"finish_reason":"stop"}]"#, "null");
    usage
        .push(stop.as_bytes(), "up", UsageMode::Typed)
        .unwrap()
        .0
        .unwrap();
    let frames = finished(&mut usage);
    let [report] = frames.as_slice() else {
        panic!("expected exactly one closing report");
    };
    let closing = serde_json::to_value(report).unwrap();
    assert_eq!(closing.pointer("/usage/cost").is_some(), expected);
    if expected {
        assert_eq!(closing.pointer("/usage/cost").unwrap(), cost);
    }
}

#[test]
fn an_empty_extension_object_opens_a_priced_delta() {
    let mut usage = Accumulator::default();
    let chunk = event(
        r#"[{"index":0,"delta":{"provider_specific_fields":{},"audio":null}}]"#,
        r#"{"cost":0.1}"#,
    );
    let (visible, _) = usage
        .push(chunk.as_bytes(), "up", UsageMode::Typed)
        .unwrap();
    let opening: Json = serde_json::from_str(
        r#"[{"index":0,"delta":{"role":"assistant","provider_specific_fields":{}}}]"#,
    )
    .unwrap();
    assert_eq!(visible.unwrap()["choices"], opening);
}

#[test]
fn empty_extensions_do_not_make_a_priced_later_delta_visible() {
    let mut usage = Accumulator::default();
    let opening = event(r#"[{"index":0,"delta":{"content":"a"}}]"#, "null");
    usage
        .push(opening.as_bytes(), "up", UsageMode::Typed)
        .unwrap()
        .0
        .unwrap();
    let chunk = event(
        r#"[{"index":0,"delta":{"provider_specific_fields":{},"images":[],"audio":null}}]"#,
        r#"{"cost":0.1}"#,
    );
    assert!(
        usage
            .push(chunk.as_bytes(), "up", UsageMode::Typed)
            .unwrap()
            .0
            .is_none()
    );
}

#[rstest]
#[case::unasked_priced(false, r#"{"cost":0.5}"#)]
#[case::unasked_unpriced(false, "null")]
#[case::requested_unpriced(true, "null")]
fn separate_stop_when_assembling_usage(#[case] include_usage: bool, #[case] report: &str) {
    let mut usage = Accumulator::new(include_usage, &Vec::<String>::new(), None, 0x1_0000, None);
    let combined = event(
        r#"[{"index":0,"delta":{"content":"hi"},"finish_reason":"length"}]"#,
        report,
    );
    let visible = usage
        .push(combined.as_bytes(), "up", UsageMode::Typed)
        .unwrap()
        .0
        .unwrap();
    assert!(
        !serde_json::to_string(&visible)
            .unwrap()
            .contains("finish_reason")
    );
    let frames = finished(&mut usage);
    let stop = serde_json::to_string(&frames[0]).unwrap();
    assert!(stop.contains(r#""finish_reason":"length""#));
    assert_eq!(frames.len(), if include_usage { 2 } else { 1 });
}

#[rstest]
#[case::trace_only("", None, r#"{"cost":0.5}"#)]
#[case::with_citation(r#","citations":["a"]"#, Some("a"), r#"{"cost":0.5}"#)]
#[case::unpriced_trace("", None, "null")]
fn grafted_trace_keeps_other_provider_fields(
    #[case] fields: &str,
    #[case] citation: Option<&str>,
    #[case] report: &str,
) {
    let choice = format!(
        r#"[{{"index":0,"delta":{{"provider_specific_fields":{{"trace":{{"action":"NONE"}}{fields}}}}}}}]"#
    );
    let trace = event(&choice, report);
    let mut usage = Accumulator::default();
    let stop = event(r#"[{"index":0,"delta":{},"finish_reason":"stop"}]"#, "null");
    usage
        .push(stop.as_bytes(), "up", UsageMode::Grafted)
        .unwrap()
        .0
        .unwrap();
    let (frame, _) = usage
        .push(trace.as_bytes(), "up", UsageMode::Grafted)
        .unwrap();
    let visible = serde_json::to_value(frame.unwrap()).unwrap();
    assert_eq!(visible.pointer("/trace/action").unwrap(), "NONE");
    let provider = visible.pointer("/choices/0/delta/provider_specific_fields");
    assert_eq!(provider.is_some(), citation.is_some());
    if let Some(expected) = citation {
        assert_eq!(provider.unwrap().pointer("/citations/0").unwrap(), expected);
    }
    assert!(visible.get("usage").is_none());
}

#[rstest]
#[case::eof(false)]
#[case::read_error(true)]
#[tokio::test]
async fn wrapper_relays_usage_before_ending(#[case] fails: bool) {
    let mut request =
        ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hi"}],"stream":true}"#)
            .unwrap();
    request.retain_stream_usage = true;
    let report = event(
        r#"[{"index":0,"delta":{"content":"hi"}}]"#,
        r#"{"prompt_tokens":4,"completion_tokens":3,"total_tokens":7,"cost":0.2}"#,
    );
    let chunk = ProviderChunk::Json(Box::new(serde_json::from_str(&report).unwrap()));
    let failure = fails.then(|| Err(io::Error::other("read failed")));
    let upstream = stream::iter(iter::once(Ok(chunk)).chain(failure))
        .map(|item| item.map_err(|error| -> Box<dyn Error> { Box::new(error) }));
    let mut encoded = provider_frames(upstream, "chatgpt", &request, "up");
    let bytes = encoded.next().await.unwrap().unwrap();
    let data = bytes.strip_prefix(b"data: ").unwrap();
    let frame: JsonObject = serde_json::from_slice(data).unwrap();
    let usage = serde_json::to_value(frame.get("usage").unwrap()).unwrap();
    assert_eq!(usage.get("total_tokens").unwrap(), 7_i64);
    assert_eq!(
        usage.get("cost").unwrap().as_number().unwrap().to_string(),
        "0.2"
    );
    let next = encoded.next().await.unwrap();
    if fails {
        assert!(matches!(next, Err(HttpError::Timeout)));
    } else {
        let stop = next.unwrap();
        let stop_data = stop.strip_prefix(b"data: ").unwrap();
        let stop_frame: JsonObject = serde_json::from_slice(stop_data).unwrap();
        let body = serde_json::to_value(stop_frame).unwrap();
        assert_eq!(body.pointer("/choices/0/finish_reason").unwrap(), "stop");
    }
    assert!(encoded.next().await.is_none());
}

#[test]
fn priced_content_omits_null_and_unknown_delta_fields() {
    let mut usage = Accumulator::default();
    let report = event(
        r#"[{"index":0,"delta":{"content":"hi","audio":null,"unrecognized":"value"}}]"#,
        r#"{"cost":0.2}"#,
    );
    let (visible, private) = usage.push(report.as_bytes(), "", UsageMode::Typed).unwrap();
    let body = serde_json::to_value(visible.unwrap()).unwrap();
    let delta = body.pointer("/choices/0/delta").unwrap();
    assert_eq!(delta.get("content").unwrap(), "hi");
    assert!(delta.get("unrecognized").is_none());
    assert!(delta.get("audio").is_none());
    let logged = serde_json::to_value(private.unwrap()).unwrap();
    assert_eq!(logged.pointer("/choices/0/delta").unwrap(), delta);
    assert_eq!(logged.pointer("/usage/cost").unwrap().to_string(), "0.2");
}

#[tokio::test]
async fn text_headers() {
    use crate::prepared::tests::text_headers as fixture;

    use crate::prepared::PreparedRequest;
    let model = "gpt-4o";
    let request = fixture::chat(model);
    let target = fixture::target(model);
    let PreparedRequest::Chat(sent) = fixture::prepare("openai", target, &request).await else {
        panic!("expected chat")
    };
    fixture::wire(&sent.http.headers, &sent.http.body);
}

const EXTENDED_REPLY: &str = r#"{"id":"c","object":"chat.completion","created":7,"model":"provider-v2","choices":[{"index":0,"message":{"role":"assistant","content":"hi","provider_specific_fields":{"citations":["a"]}},"finish_reason":"stop"}]}"#;

#[rstest]
#[case::renamed(Some("alpha"), "alpha", Some("provider-v2"))]
#[case::same_name(Some("provider-v2"), "provider-v2", None)]
fn an_extended_reply_keeps_the_provider_model_only_after_a_restamp(
    #[case] requested: Option<&str>,
    #[case] model: &str,
    #[case] provider_model: Option<&str>,
) {
    let ChatCompletion::AiohttpOpenAi(reply) =
        completion(EXTENDED_REPLY.as_bytes(), requested).unwrap()
    else {
        panic!("provider fields answer the extended chat shape");
    };
    let sent = serde_json::to_value(&*reply).unwrap();
    assert_eq!(sent.pointer("/model").unwrap(), model);
    let kept = reply
        .hidden_params
        .as_ref()
        .and_then(|hidden| hidden.provider_model.as_deref());
    assert_eq!(kept, provider_model);
    assert_eq!(
        sent.pointer("/_hidden_params/provider_model").is_some(),
        provider_model.is_some()
    );
}
