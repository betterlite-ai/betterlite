use super::support::{FakeMetadata, Harness, args_from, dig, json, prepared_call, request};
use super::{USER, answer_choices, body_text, mapped as map_error};
use crate::call_setup::{RequestMap, correlation::CallOutcome};
use crate::call_wrapper::error::{CallError, class_name, class_status};
use crate::call_wrapper::target::CallTarget;
use crate::completion_call::error::{CompletionCallError, into_call_error};
use crate::completion_call::target::MAX_MODEL_LIST_DEPLOYMENTS;
use crate::completion_call::{mock_pricing, request};
use crate::completion_request::args::JsonObject;
use crate::completion_request::call::{
    MockCall, ModelListCall, PreparedCall, PreparedCompletion, PreparedTimeout,
    PreparedTimeoutPhases,
};
use crate::completion_request::error::CompletionRequestError::BillingModel;
use crate::completion_request::error::PricingFailure::{Full, TooLarge};
use crate::completion_request::error::{CompletionRequestError, PricingFailure};
use crate::completion_request::ports::{MAX_REGISTERED_BYTES, MAX_REGISTERED_PRICES};
use crate::completion_request::ports::{PricingRegistration as _, RetainedPricing as Prices};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::mock::chat::{Rates, mock_prices};
use betterlite_error::error::class_message;
use betterlite_http::error::HttpError;
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_models::price_lookup::PriceLookup as _;
use betterlite_models::request_pricing::register::CustomPricingRequest;
use betterlite_models::tool_signals::{error::ToolSignalError, kwargs::get_web_search_options};
use betterlite_models::{billed_tokens::BilledTokenError, decisions::Json};
use betterlite_models::{price_fields::PriceFields, source::CatalogStore};
use betterlite_streaming::provider_chunk_decode::chunk::as_object;
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError;
use betterlite_streaming::provider_chunk_decode::wrapper::WrapperError;
use betterlite_streaming::stream_chunk_shaping::records::{
    JsonValue, StreamChoice, StreamChunk, StreamDelta,
};
use betterlite_streaming::stream_chunk_shaping::usage_totals::resolve_provider_reported_cost;
use rstest::rstest;
use rust_decimal::Decimal;
use std::{error::Error as _, time::Duration};
fn streaming_call() -> PreparedCall {
    let mut call = prepared_call("gpt-4o");
    call.stream = true;
    call
}
#[tokio::test]
async fn target_dispatch_returns_the_finished_response() {
    let harness = Harness::new();
    let call = request(&format!(r#"{{"model":"gpt-4o","messages":[{USER}]}}"#));
    let outcome = harness.target().call(call, None).await.unwrap();
    let answer = body_text(&outcome).unwrap();
    let choices = answer_choices(answer);
    let content = dig(&choices[0], &["message", "content"]);
    assert_eq!(content, Some(&Json::Text(String::from("hello"))));
    let seen = harness.chat.seen();
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].stream);
    assert_eq!(seen[0].model.as_deref(), Some("gpt-4o"));
}
fn stream_chunks(outcome: CallOutcome, from_mock: bool) -> Vec<Json> {
    let CallOutcome::ChatStream(stream) = outcome else {
        panic!("a streaming call answers a chat stream");
    };
    assert_eq!(stream.converted_from_mock, from_mock);
    let Json::List(chunks) = stream.model_response else {
        panic!("the stream holds its chunks");
    };
    chunks
}
#[tokio::test]
async fn target_stream_call_returns_the_chat_stream() {
    let harness = Harness::new();
    harness.chat.streams(&[
        "data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"he\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chunk-2\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"llo\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ]);
    let text = format!(r#"{{"model":"gpt-4o","messages":[{USER}],"stream":true}}"#);
    let outcome = harness.target().call(request(&text), None).await.unwrap();
    let chunks = stream_chunks(outcome, false);
    assert_eq!(chunks.len(), 2);
    assert!(dig(&chunks[1], &["choices"]).is_some());
    assert!(harness.chat.seen()[0].stream);
}
#[rstest]
#[case::unknown(r#""model":"missing-model","#)]
#[case::missing("")]
#[tokio::test]
async fn target_unknown_model_fails_as_a_bad_request(#[case] model: &str) {
    let harness = Harness::new();
    let text = format!(r#"{{{model}"messages":[{USER}]}}"#);
    let call = request(&text);
    let error = harness.target().call(call, None).await.unwrap_err();
    assert_eq!(class_name(&error.class), "BadRequestError");
    assert_eq!(class_status(&error.class), Some(400));
}
type TargetResult<Failure = CompletionCallError> = Result<CallOutcome, Failure>;
async fn run_models(harness: &Harness, models: &[&str]) -> TargetResult {
    let target = harness.target();
    let deployments = models
        .iter()
        .map(|name| request(&format!(r#"{{"model":"{name}"}}"#)))
        .collect();
    let call = ModelListCall {
        deployments,
        args: args_from(&format!(r#"{{"model":"gpt-4o","messages":[{USER}]}}"#)),
    };
    Box::pin(target.run(PreparedCompletion::ModelList(call), &target, false, None)).await
}
#[tokio::test]
async fn target_model_list_skips_a_failed_deployment() {
    let outcome = run_models(&Harness::new(), &["missing-model", "gpt-4o"])
        .await
        .unwrap();
    let answer = body_text(&outcome).unwrap();
    assert_eq!(dig(answer, &["id"]), Some(&json(r#""chatcmpl-1""#)));
}
#[tokio::test]
async fn target_model_list_without_an_answer_names_the_failure() {
    let error = run_models(&Harness::new(), &["missing-model"])
        .await
        .unwrap_err();
    assert!(matches!(&error, CompletionCallError::Call(_)));
    assert!(error.to_string().contains("missing-model"));
}
#[tokio::test]
async fn target_model_list_at_the_deployment_cap_runs_the_race() {
    let models = ["gpt-4o"; MAX_MODEL_LIST_DEPLOYMENTS];
    let outcome = run_models(&Harness::new(), &models).await.unwrap();
    assert!(body_text(&outcome).is_some());
}
#[tokio::test]
async fn target_model_list_over_the_deployment_cap_is_refused() {
    let harness = Harness::new();
    let target = harness.target();
    let too_many = MAX_MODEL_LIST_DEPLOYMENTS.saturating_add(1);
    let models = vec!["gpt-4o"; too_many];
    let error = run_models(&harness, &models).await.unwrap_err();
    assert!(matches!(
        &error,
        CompletionCallError::TooManyDeployments { count, maximum }
            if *count == too_many && *maximum == MAX_MODEL_LIST_DEPLOYMENTS
    ));
    assert!(harness.chat.seen().is_empty(), "no provider call starts");
    let mapped = into_call_error(&error, "gpt-4o", "", &target.redactor);
    assert_eq!(class_status(&mapped.class), Some(400));
}
async fn run_prepared(mut call: PreparedCall, kwargs: RequestMap, is_async: bool) -> TargetResult {
    let harness = Harness::new();
    let target = harness.target();
    call.kwargs = kwargs;
    let mock = MockCall {
        call,
        acompletion: is_async,
        mock_delay: None,
        prompt_tokens: None,
    };
    Box::pin(target.run(PreparedCompletion::Mock(mock), &target, is_async, None)).await
}
#[tokio::test]
async fn target_mock_answers_from_the_mock_response() {
    let kwargs = request(r#"{"mock_response":"hi"}"#);
    let call = prepared_call("gpt-4o");
    let outcome = Box::pin(run_prepared(call, kwargs, false)).await.unwrap();
    let answer = body_text(&outcome).unwrap();
    let first = &answer_choices(answer)[0];
    assert_eq!(dig(first, &["message", "content"]), Some(&json(r#""hi""#)));
    assert_eq!(dig(answer, &["id"]), Some(&json(r#""chatcmpl-call-1""#)));
    assert!(matches!(
        dig(answer, &["created"]),
        Some(Json::Number(number)) if number.as_u64() == Some(1_700_000_000)
    ));
}
async fn mock_error(kwargs: RequestMap) -> (CompletionCallError, String) {
    let run = Box::pin(run_prepared(streaming_call(), kwargs, false));
    let error = run.await.unwrap_err();
    let failure = map_error(&error);
    assert_eq!(class_status(&failure.class), Some(400));
    (error, class_message(&failure.class))
}
#[rstest]
#[case::response("mock_response")]
#[case::tool_calls("mock_tool_calls")]
#[tokio::test]
async fn malformed_mock_names_the_argument(#[case] field: &str) {
    let kwargs = RequestMap::from([(field.to_owned(), Json::Bool(true))]);
    let (error, message) = Box::pin(mock_error(kwargs)).await;
    assert!(error.source().unwrap().is::<serde_json::Error>());
    assert!(message.contains(field));
}
#[tokio::test]
async fn target_mock_stream_is_a_chat_stream() {
    let kwargs = request(r#"{"mock_response":"hello"}"#);
    let outcome = Box::pin(run_prepared(streaming_call(), kwargs, true));
    let chunks = stream_chunks(outcome.await.unwrap(), true);
    assert_eq!(chunks.len(), 2, "five characters in three-character deltas");
}
fn supplied_request(chunk: Json) -> RequestMap {
    let text = format!(r#"{{"model":"gpt-4o","messages":[{USER}],"stream":true}}"#);
    let mut call = request(&text);
    call.insert(String::from("mock_response"), Json::List(vec![chunk]));
    call
}
async fn call_mock(harness: &Harness, call: RequestMap, sync: bool) -> TargetResult<CallError> {
    if sync {
        harness.target().call(call, None).await
    } else {
        harness.async_target().call(call, None).await
    }
}
fn sentinel_request() -> RequestMap {
    let chunk = r#"{"object":"chat.completion.chunk","id":"sample","model":"custom","created":4,"choices":[{"index":0,"delta":{"content":"litellm.RateLimitError"}}]}"#;
    let mut call = supplied_request(json(chunk));
    call.insert(String::from("model"), json(r#""openai/gpt-4o""#));
    call.insert(String::from("n"), json("2"));
    call
}
fn include_usage(call: &mut RequestMap) {
    let options = json(r#"{"include_usage":true}"#);
    call.insert("stream_options".to_owned(), options);
}
const BOTH: &str =
    r#""prompt_tokens_details":{"web_search_requests":2,"google_maps_grounding_requests":2}"#;
const SEARCH_USAGE: &str = r#""server_tool_use":{"web_search_requests":2}"#;
#[rstest]
#[case::one_hour_writes("claude-sonnet-4-5",
    r#""prompt_tokens_details":{"cache_write_tokens":80,"cache_creation_token_details":{"ephemeral_1h_input_tokens":80}}"#, 555, 6)]
#[case::cached_audio("gpt-audio",
    r#""prompt_tokens_details":{"text_tokens":60,"audio_tokens":40,"cached_tokens":20,"cached_tokens_details":{"audio_tokens":20}}"#, 850, 6)]
#[case::us("claude-sonnet-4-6", r#""inference_geo":"US""#, 3465, 7)]
#[case::fast("claude-opus-4-8", r#""speed":"fast""#, 105, 5)]
#[case::standard("claude-opus-4-8", r#""speed":"standard""#, 525, 6)]
#[case::search("claude-sonnet-4-5", SEARCH_USAGE, 20_315, 6)]
#[case::google_search_fallback("gemini-2.5-flash", r#""prompt_tokens_details":{"web_search_requests":0},"server_tool_use":{"web_search_requests":2}"#, 350_325, 7)]
#[case::prompt_defaults("gemini-2.5-computer-use-preview-10-2025", BOTH, 60_135, 6)]
#[case::maps_query_default("gemini-robotics-er-2-preview", BOTH, 56_105, 6)]
#[case::per_query("gemini-3-flash-preview", BOTH, 56_053, 6)]
#[case::unpriced_search("gpt-4o", SEARCH_USAGE, 26, 5)]
#[tokio::test]
async fn supplied_cache_breakdown(
    #[case] model: &str,
    #[case] details: &str,
    #[case] amount: i64,
    #[case] scale: u32,
) {
    let mut harness = Harness::new();
    harness.metadata = FakeMetadata::resolving(model);
    harness.metadata.resolved_provider = match model.split('-').next() {
        Some("claude") => Some("anthropic"),
        Some("gemini") if model == "gemini-2.5-flash" => Some("vertex_ai"),
        Some("gemini") => Some("gemini"),
        Some(_) | None => None,
    };
    let mut chunk = request(r#"{"id":"sample","choices":[{"delta":{"content":"hi"}}]}"#);
    let usage = format!(r#"{{"prompt_tokens":100,"completion_tokens":1,{details}}}"#);
    chunk.insert("usage".to_owned(), json(&usage));
    let mut call = supplied_request(Json::Object(chunk));
    include_usage(&mut call);
    let chunks = mock_chunks(harness.target().call(call, None).await.unwrap());
    check_cost(&chunks[2], amount, scale);
}
fn check_cost(chunk: &StreamChunk, amount: i64, scale: u32) {
    let cost = chunk.usage.as_ref().unwrap().cost.as_ref();
    let actual = cost.map(|value| resolve_provider_reported_cost(value).unwrap());
    assert_eq!(actual, (amount > 0).then(|| Decimal::new(amount, scale)));
}
const GROQ_TOOLS: &str = r#""server_tool_use":{"web_search_requests":2,"browser_open_requests":3}"#;
const GROQ_PROMPT: &str = r#""server_tool_use":{"browser_open_requests":3},"prompt_tokens_details":{"web_search_requests":0}"#;
const CITED: &str = r#"{"annotations":[{"type":"url_citation"}]}"#;
const MAPS: &str = r#""prompt_tokens_details":{"google_maps_grounding_requests":2}"#;
const LOW: &str = r#"{"search_context_cost_per_query":{"search_context_size_low":0.4}}"#;
const MEDIUM: &str = r#"{"search_context_cost_per_query":{"search_context_size_medium":0.4}}"#;
const SEARCH_LOW: &str = r#"{"web_search_options":{"search_context_size":"low"}}"#;
const TOOL_LOW: &str = r#"{"tools":[{"type":"function"},{"search_context_size":"low"}]}"#;
#[rstest]
#[case::groq("groq/openai/gpt-oss-120b", GROQ_TOOLS, "{}", ("{}", "{}"), Some(13))]
#[case::groq_prompt("groq/openai/gpt-oss-120b", GROQ_PROMPT, "{}", ("{}", "{}"), Some(3))]
#[case::vertex_maps("vertex_ai/claude-opus-4-5", MAPS, "{}", ("{}", "{}"), Some(25))]
#[case::preview_count("gpt-4o-search-preview", GROQ_TOOLS, "{}", ("{}", "{}"), Some(25))]
#[case::preview_cited("gpt-4o-search-preview", "", CITED, ("{}", "{}"), Some(25))]
#[case::preview_unsearched("gpt-4o-search-preview", "", "{}", ("{}", "{}"), None)]
#[case::preview_low("gpt-4o-search-preview", "", CITED, (LOW, SEARCH_LOW), Some(400))]
#[case::preview_tool_low("gpt-4o-search-preview", "", CITED, (LOW, TOOL_LOW), Some(400))]
#[case::preview_high_merged("gpt-4o-search-preview", "", CITED, (r#"{"search_context_cost_per_query":{"search_context_size_low":0.4,"search_context_size_medium":0.1}}"#, r#"{"tools":[{"type":"web_search","search_context_size":"high"}]}"#), Some(25))]
#[case::perplexity("perplexity/sonar", GROQ_TOOLS, "{}", ("{}", "{}"), None)]
#[case::perplexity_search("perplexity/sonar", BOTH, "{}", ("{}", "{}"), Some(10))]
#[case::xai("xai/grok-4.3", GROQ_TOOLS, "{}", (MEDIUM, "{}"), None)]
#[case::grounding_overrides("gemini/gemini-2.5-flash", BOTH, "{}", (r#"{"search_context_cost_per_query":{"search_context_size_medium":0.4},"google_maps_grounding_cost_per_query":0.3}"#, SEARCH_LOW), Some(700))]
#[case::grounding_catalog("gemini/gemini-2.5-flash", BOTH, "{}", ("{}", "{}"), Some(60))]
fn supplied_tool_fees(
    #[case] model: &str,
    #[case] tools: &str,
    #[case] delta: &str,
    #[case] inputs: (&str, &str),
    #[case] cost: Option<i64>,
) {
    let (rates, search) = inputs;
    let chunk = format!(r#"{{"model":"{model}","choices":[{{"index":0,"delta":{delta}}}]}}"#);
    let first = serde_json::from_str(&chunk).unwrap();
    let mut usage = serde_json::from_str(&format!("{{{tools}}}")).unwrap();
    let given: PriceFields = serde_json::from_str(rates).unwrap();
    let options = get_web_search_options(&request(search)).unwrap();
    let store = CatalogStore::bundled();
    let tool_rates = (&given, options.as_ref());
    mock_pricing::price(&mut usage, &first, &store, Rates::default(), tool_rates).unwrap();
    assert_eq!(usage.cost, cost.map(|amount| Decimal::new(amount, 3)));
}
#[tokio::test]
async fn supplied_stream_keeps_the_delta_and_adds_stop() {
    let mut harness = Harness::new();
    harness.metadata = FakeMetadata::resolving("gpt-4o");
    let call = sentinel_request();
    let chunks = mock_chunks(harness.target().call(call.clone(), None).await.unwrap());
    assert_eq!(chunks.len(), 2);
    let delta = &chunks[0].choices[0].delta;
    assert_eq!(delta.content.as_deref(), Some("litellm.RateLimitError"));
    assert_eq!(delta.role.as_deref(), Some("assistant"));
    assert_eq!(chunks[0].choices[0].finish_reason, None);
    assert_eq!(chunks[0].hidden_params["response_cost"], JsonValue::Null);
    assert_eq!(chunks[1].hidden_params["response_cost"], JsonValue::Null);
    let finish = &chunks[1].choices[0];
    assert_eq!(finish.finish_reason.as_deref(), Some("stop"));
    assert_eq!(finish.delta, StreamDelta::default());
    assert!(chunks[1].hidden_params.contains_key("usage"));
    assert!(chunks.iter().all(|chunk| chunk.usage.is_none()));
    let mut with_usage = call;
    include_usage(&mut with_usage);
    let outcome = harness.async_target().call(with_usage, None).await.unwrap();
    let counted = mock_chunks(outcome);
    assert_eq!(counted.len(), 3);
    assert_eq!(counted[0].choices, chunks[0].choices);
    assert_eq!(counted[1].choices, chunks[1].choices);
    assert!(!counted[1].hidden_params.contains_key("usage"));
    assert_eq!(counted[2].choices, [StreamChoice::default()]);
    let usage = counted[2].usage.as_ref().unwrap();
    assert_eq!(usage.prompt_tokens, 8);
    assert_eq!(usage.completion_tokens, 7);
    assert_eq!(usage.total_tokens, 15);
    check_cost(&counted[2], 9, 5);
    assert!(counted.iter().all(|chunk| chunk.model == "gpt-4o"));
    assert!(chunks.iter().all(|chunk| chunk.model == "gpt-4o"));
    assert!(harness.chat.seen().is_empty());
}
fn mock_chunks(outcome: CallOutcome) -> Vec<StreamChunk> {
    let encoded = serde_json::to_value(stream_chunks(outcome, true)).unwrap();
    let chunks: Vec<StreamChunk> = serde_json::from_value(encoded).unwrap();
    assert!(chunks.iter().all(|chunk| chunk.id == "sample"
        && chunk.created == 1_700_000_000
        && chunk.hidden_params["created_at"].as_i64() == Some(chunk.created)
        && chunk.object == "chat.completion.chunk"));
    chunks
}
#[tokio::test]
async fn finished_mock_has_no_second_finish() {
    let harness = Harness::new();
    let chunk = json(r#"{"id":"sample","choices":[{"delta":{},"finish_reason":"length"}]}"#);
    let mut call = supplied_request(chunk);
    let implicit = mock_chunks(harness.target().call(call.clone(), None).await.unwrap());
    let params = &implicit[0].hidden_params;
    assert_eq!(params["response_cost"], JsonValue::Null);
    let counts = as_object(&params["usage"]).unwrap();
    assert_eq!(counts["total_tokens"].as_i64(), Some(0));
    assert!(!counts.contains_key("cost"));
    let options = json(r#"{"include_usage":false}"#);
    call.insert("stream_options".to_owned(), options);
    let chunks = mock_chunks(harness.target().call(call, None).await.unwrap());
    assert_eq!(chunks.len(), 1);
    assert!(!chunks[0].hidden_params.contains_key("usage"));
    let price = resolve_provider_reported_cost(&chunks[0].hidden_params["response_cost"]);
    assert_eq!(price, Some(Decimal::new(2, 5)));
    let finish = &chunks[0].choices[0];
    assert_eq!(finish.finish_reason.as_deref(), Some("length"));
}
#[test]
fn pricing_error_keeps_its_source() {
    let signal = CompletionRequestError::from(ToolSignalError::OptionsNotMapping);
    let invalid = CompletionCallError::from(signal);
    assert!(invalid.source().unwrap().is::<ToolSignalError>());
    let error = CompletionCallError::from(BilledTokenError::Overflow);
    assert!(error.source().unwrap().is::<BilledTokenError>());
    let failure = map_error(&error);
    assert_eq!(class_status(&failure.class), Some(400));
    assert!(class_message(&failure.class).contains("billed token arithmetic overflowed"));
}
#[rstest]
#[tokio::test]
async fn supplied_finish_has_final_hidden_cost(#[values(true, false)] sync: bool) {
    let harness = Harness::new();
    let chunk = r#"{"id":"sample","usage":{"prompt_tokens":21,"completion_tokens":13},"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}"#;
    let call = supplied_request(json(chunk));
    let chunks = mock_chunks(call_mock(&harness, call, sync).await.unwrap());
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].usage.is_none());
    let initial = as_object(&chunks[0].hidden_params["initial_usage"]).unwrap();
    assert_eq!(initial["total_tokens"].as_i64(), Some(34));
    let counts = as_object(&chunks[0].hidden_params["usage"]).unwrap();
    let cost = resolve_provider_reported_cost(&counts["cost"]);
    assert_eq!(cost, Some(Decimal::new(1825, 7)));
    let details = as_object(&counts["completion_tokens_details"]).unwrap();
    assert_eq!(details["text_tokens"].as_i64(), Some(13));
}
#[rstest]
#[tokio::test]
async fn empty_delta_still_closes_without_usage(#[values(true, false)] sync: bool) {
    let harness = Harness::new();
    let mut call = supplied_request(json(r#"{"id":"sample","choices":[{"delta":{}}]}"#));
    include_usage(&mut call);
    let chunks = mock_chunks(call_mock(&harness, call, sync).await.unwrap());
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].choices[0].finish_reason.as_deref(), Some("stop"));
    assert_eq!(chunks[1].choices, [StreamChoice::default()]);
    assert!(chunks[1].usage.is_none());
}
fn usage_request(choices: &str) -> RequestMap {
    let mut call = supplied_request(json(&format!(
        r#"{{"object":"chat.completion.chunk","id":"sample","choices":{choices},
            "usage":{{"prompt_tokens":21,"completion_tokens":13,"total_tokens":34}}}}"#
    )));
    include_usage(&mut call);
    call
}
#[tokio::test]
async fn supplied_usage_moves_to_the_last_chunk() {
    let harness = Harness::new();
    let call = usage_request(r#"[{"index":0,"delta":{"content":"part"}}]"#);
    let chunks = mock_chunks(harness.target().call(call.clone(), None).await.unwrap());
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].choices[0].delta.content.as_deref(), Some("part"));
    assert!(chunks[0].usage.is_none());
    assert!(chunks[0].hidden_params.contains_key("usage"));
    assert_eq!(chunks[0].hidden_params["response_cost"], JsonValue::Null);
    assert!(chunks[1].usage.is_none());
    assert_eq!(chunks[1].choices[0].finish_reason.as_deref(), Some("stop"));
    let usage = chunks[2].usage.as_ref().unwrap();
    assert_eq!(usage.prompt_tokens, 21);
    assert_eq!(usage.completion_tokens, 13);
    assert_eq!(usage.total_tokens, 34);
    let asynchronous = mock_chunks(harness.async_target().call(call, None).await.unwrap());
    assert!(!asynchronous[0].hidden_params.contains_key("usage"));
    assert_eq!(asynchronous[2].usage.as_ref(), Some(usage));
}
#[tokio::test]
async fn supplied_finish_error_names_the_cause() {
    let kwargs = supplied_request(json(
        r#"{
        "object":"chat.completion.chunk","id":"sample",
        "choices":[{"index":0,"delta":{},"finish_reason":"error"}]
    }"#,
    ));
    let (error, message) = Box::pin(mock_error(kwargs)).await;
    assert!(matches!(
        error.source().unwrap().downcast_ref::<WrapperError>(),
        Some(WrapperError::Chunk(ProviderChunkError::FinishReasonError { provider })) if provider == "openai"
    ));
    assert!(message.contains("finish_reason: error"));
}
#[tokio::test]
async fn usage_alone_is_suppressed_until_the_end() {
    let harness = Harness::new();
    let call = usage_request("[]");
    let chunks = mock_chunks(harness.target().call(call, None).await.unwrap());
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].choices[0].finish_reason.as_deref(), Some("stop"));
    assert_eq!(chunks[1].usage.as_ref().unwrap().total_tokens, 34);
}
#[test]
fn billing_lookup_preserves_catalog_prices() {
    let catalog = mock_prices(CatalogStore::bundled());
    let pricing = Prices::default();
    let lookup = request::BillingLookup(&catalog, &pricing);
    let provider = Some("openai");
    let info = lookup.effective_model_info("gpt-4o", provider).unwrap();
    let entry = lookup.effective_priced_model("gpt-4o", provider).unwrap();
    assert!(info.contains_key("input_cost_per_token"));
    assert!(entry.record.contains_key("output_cost_per_token"));
}
const PAIR: &str = r#""input_cost_per_token":0.1,"output_cost_per_token":0.2"#;
const EAST: &str = r#""metadata":{"model_info":{"id":"east"}}"#;
const NUMERIC: &str = r#""litellm_metadata":{"model_info":{"id":12}}"#;
const TIER: &str = r#""tiered_pricing":[{"range":[0,100],"input_cost_per_token":0.5,"output_cost_per_token":0.7,"name":"standard"}]"#;
const BASE: &[&str] = &[PAIR, r#""model":"priced-base""#];
const ALIAS: &str = r#""model":"openai/alias/priced-base""#;
const COUNTED: &str = r#""mock_response":[{"id":"sample","choices":[{"delta":{"content":"hi"}}],"usage":{"prompt_tokens":8,"completion_tokens":1,"total_tokens":9}}]"#;
#[rstest]
#[case::direct(&[PAIR], &[], 56, 1)]
#[case::requested_alias(BASE, &[ALIAS, COUNTED], 1, 0)]
#[case::alias_unknown_base(BASE, &[ALIAS, COUNTED, r#""base_model":"custom""#], 0, 0)]
#[case::alias_unknown_reported(BASE, &[ALIAS, r#""mock_response":[{"id":"sample","model":"custom","choices":[{"delta":{"content":"hi"}}],"usage":{"prompt_tokens":8,"completion_tokens":1,"total_tokens":9}}]"#], 0, 0)]
#[case::priced_deployment(BASE, &[ALIAS, COUNTED, EAST, r#""model_info":{"output_cost_per_token":0.4}"#], 4, 1)]
#[case::numeric_id(&[PAIR, NUMERIC], &[r#""metadata":{"model_info":{"id":"12"}}"#, r#""model_info":{"input_cost_per_token":0.2}"#], 56, 1)]
#[case::registered_alias(BASE, &[r#""base_model":"alias/priced-base""#], 56, 1)]
#[case::router_isolated(&[PAIR, EAST], &[], 175, 6)]
#[case::unknown_reported(&[PAIR], &[r#""base_model":"custom""#], 56, 1)]
#[case::unknown_with_tiers(&[PAIR, TIER], &[r#""base_model":"custom""#], 259, 1)]
#[case::router_unpriced_call(&[PAIR, EAST], &[EAST, r#""model_info":{"mode":"chat"}"#], 175, 6)]
#[case::router_retained(&[PAIR, EAST], &[EAST, r#""model_info":{"input_cost_per_token":0.2}"#], 56, 1)]
#[case::unpriced_deployment(&[PAIR], &[EAST, r#""model_info":{"search_context_cost_per_query":{"search_context_size_medium":0.5}}"#], 56, 1)]
#[case::deployment_tier(&[], &[EAST, r#""model_info":{"tiered_pricing":[{"range":[0,100],"input_cost_per_token":0.5,"output_cost_per_token":0.7}]}"#], 259, 1)]
#[case::request_over_deployment(&[], &[PAIR, EAST, r#""model_info":{"input_cost_per_token":0.5}"#], 56, 1)]
#[case::deployment_output(&[], &[EAST, r#""model_info":{"output_cost_per_token":0.2}"#], 14, 1)]
#[case::open_tier(&[], &[EAST, r#""model_info":{"tiered_pricing":[{"range":[0,100],"input_cost_per_token":0.5}]}"#], 2_100_007, 5)]
#[case::lone_rate_tier(&[], &[r#""input_cost_per_token":0.1"#, TIER], 175, 6)]
#[case::pair_tier(&[], &[PAIR, TIER], 259, 1)]
#[case::lone_output_on_deployment(&[], &[EAST, r#""model_info":{"input_cost_per_token":0.1}"#, r#""output_cost_per_token":0.4"#], 42, 1)]
#[case::lone_output_after_pair(&[PAIR, EAST], &[EAST, r#""model_info":{"input_cost_per_token":0.3}"#, r#""output_cost_per_token":0.4"#], 56, 1)]
#[case::open_search(&[], &[PAIR, r#""search_context_cost_per_query":{"search_context_size_medium":0.5,"note":"open"}"#], 56, 1)]
#[tokio::test]
async fn retained_prices_follow_the_billed_entry(
    #[case] earlier: &[&str],
    #[case] billed: &[&str],
    #[case] amount: i64,
    #[case] scale: u32,
    #[values(true, false)] sync: bool,
) {
    let object = |parts: &[&str]| request(&format!("{{{}}}", parts.join(",")));
    let (pricing, kwargs) = (Prices::default(), object(earlier));
    let source = kwargs.get("model").and_then(as_text).unwrap_or("gpt-4o");
    register(&pricing, source, &kwargs).await.unwrap();
    let mut call = supplied_request(json(
        r#"{"id":"sample","choices":[{"delta":{"content":"hi"}}],"usage":{"prompt_tokens":42,"completion_tokens":7,"total_tokens":49}}"#,
    ));
    call.extend(object(billed));
    include_usage(&mut call);
    let mut harness = Harness::new();
    let model = as_text(&call["model"]).unwrap();
    harness.metadata = FakeMetadata::resolving(model.trim_start_matches("openai/"));
    let mut wrapper = harness.async_target();
    wrapper.inner.ports.pricing = &pricing;
    let target: &dyn CallTarget = if sync { &wrapper.inner } else { &wrapper };
    let chunks = mock_chunks(target.call(call, None).await.unwrap());
    check_cost(&chunks[2], amount, scale);
}
async fn register(table: &Prices, model: &str, kwargs: &JsonObject) -> Result<(), PricingFailure> {
    let entry = CustomPricingRequest {
        model,
        custom_llm_provider: "openai",
        kwargs,
        model_info: None,
    };
    table.register_custom_pricing(&entry).await
}
async fn full_registry(fields: &JsonObject) -> Prices {
    let pricing = Prices::default();
    for index in 0..MAX_REGISTERED_PRICES {
        let key = index.to_string();
        register(&pricing, &key, fields).await.unwrap();
    }
    pricing
}
#[tokio::test]
async fn full_registry_refuses_only_a_new_key() {
    let fields = request(&format!("{{{PAIR}}}"));
    let pricing = full_registry(&fields).await;
    let refused = register(&pricing, "extra", &fields).await;
    assert!(matches!(refused, Err(Full { limit: 4096 })));
    assert!(pricing.registered_pricing("openai/extra").is_empty());
    register(&pricing, "0", &fields).await.unwrap();
}
#[tokio::test]
async fn retained_bytes_cover_keys_and_nested_updates() {
    let pricing = Prices::default();
    let too_large = |result| matches!(result, Err(TooLarge { limit: 0x0100_0000 }));
    let large = "0".repeat(MAX_REGISTERED_BYTES);
    let input = "input_cost_per_token".to_owned();
    let number = JsonObject::from([(input, Json::Text(large.clone()))]);
    assert!(too_large(register(&pricing, "gpt-4o", &number).await));
    let mut fields = request(&format!("{{{PAIR}}}"));
    assert!(too_large(register(&pricing, &large, &fields).await));
    let id = |value: &str| json(&format!(r#"{{"model_info":{{"id":{value}}}}}"#));
    fields.insert("metadata".to_owned(), id(&format!(r#""{large}""#)));
    assert!(too_large(register(&pricing, "gpt-4o", &fields).await));
    fields.insert("metadata".to_owned(), id(&format!("1{large}")));
    assert!(too_large(register(&pricing, "gpt-4o", &fields).await));
    let key = "openai/gpt-4o";
    let search = "search_context_cost_per_query";
    let empty = format!(r#"{{"litellm_provider":"openai","{search}":{{"a":"","b":1}}}}"#);
    let overhead = key.len().saturating_add(empty.len());
    let padding = MAX_REGISTERED_BYTES.saturating_sub(overhead);
    let first = Json::Text("x".repeat(padding));
    let update = |name: &str, value| {
        let nested = Json::Object(JsonObject::from([(name.to_owned(), value)]));
        JsonObject::from([(search.to_owned(), nested)])
    };
    let add = async |item: JsonObject| register(&pricing, "gpt-4o", &item).await;
    add(update("a", first)).await.unwrap();
    add(update("b", json("1"))).await.unwrap();
    let unchanged = JsonObject::from([(search.to_owned(), Json::Object(JsonObject::new()))]);
    add(unchanged).await.unwrap();
    assert!(too_large(add(update("c", json("0"))).await));
    let extra = request(r#"{"cost_per_second":1}"#);
    assert!(too_large(register(&pricing, "other", &extra).await));
    assert!(too_large(add(extra).await));
    let original = Json::Object(pricing.registered_pricing(key));
    assert_eq!(dig(&original, &["cost_per_second"]), None);
    assert_eq!(dig(&original, &[search, "b"]), Some(&json("1")));
    assert_eq!(dig(&original, &[search, "c"]), None);
    assert_eq!(pricing.state.lock().unwrap().1, MAX_REGISTERED_BYTES);
}
const MODEL_RATES: &str = r#"{"model_info":{"input_cost_per_token":1,"output_cost_per_token":2}}"#;
#[rstest]
#[case::catalog("{}", 175, 6)]
#[case::input_only(r#"{"input_cost_per_token":0.1,"base_model":"gpt-4o-mini"}"#, 175, 6)]
#[case::output_only(r#"{"output_cost_per_token":0.2}"#, 175, 6)]
#[case::info(MODEL_RATES, 175, 6)]
#[case::reported(r#"{"mock_response":[{"object":"chat.completion.chunk","id":"sample","model":"gpt-4o-mini","created":4,"choices":[{"index":0,"delta":{"content":"litellm.RateLimitError"}}]}]}"#, 105, 7)]
#[case::base_model(r#"{"base_model":"gpt-4o-mini"}"#, 105, 7)]
#[case::info_base_model(r#"{"model_info":{"base_model":"gpt-4o-mini"}}"#, 105, 7)]
#[case::custom(r#"{"input_cost_per_token":0.1,"output_cost_per_token":0.2}"#, 56, 1)]
#[case::timed(r#"{"cost_per_second":0.5,"input_cost_per_token":0.1}"#, 420_007, 5)]
#[case::search_options(r#"{"input_cost_per_token":0.1,"output_cost_per_token":0.2,"search_context_cost_per_query":{"search_context_size_low":0.4},"web_search_options":{"search_context_size":"low"},"mock_response":[{"object":"chat.completion.chunk","id":"sample","model":"custom","created":4,"choices":[{"index":0,"delta":{"content":"litellm.RateLimitError","annotations":[{"type":"url_citation"}]}}]}]}"#, 6, 0)]
#[case::tier(r#"{"input_cost_per_token":0.1,"output_cost_per_token":0.2,"tiered_pricing":[{"range":[0,100],"input_cost_per_token":0.5,"output_cost_per_token":0.7}]}"#, 259, 1)]
#[tokio::test]
async fn admission_count_prices_the_supplied_delta(
    #[case] rates: &str,
    #[case] amount: i64,
    #[case] scale: u32,
    #[values(true, false)] sync: bool,
) {
    let mut harness = Harness::new();
    harness.metadata = FakeMetadata::resolving("gpt-4o");
    let mut call = sentinel_request();
    include_usage(&mut call);
    let reservation = json(r#"{"user_api_key_budget_reservation":{"input_tokens":42}}"#);
    call.insert("metadata".to_owned(), reservation);
    call.extend(request(rates));
    let chunks = mock_chunks(call_mock(&harness, call, sync).await.unwrap());
    let usage = chunks[2].usage.as_ref().unwrap();
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (42, 7));
    assert_eq!(usage.total_tokens, 49);
    check_cost(&chunks[2], amount, scale);
}
#[tokio::test]
async fn generated_chunks_use_the_resolved_provider() {
    let mut harness = Harness::new();
    harness.metadata = FakeMetadata::resolving("claude-3-5-sonnet-20241022");
    harness.metadata.resolved_provider = Some("anthropic");
    harness.metadata.resolved_base = Some(String::from("https://test.example"));
    let mut call = sentinel_request();
    let model = "anthropic/claude-3-5-sonnet-20241022";
    call.insert(String::from("model"), Json::Text(model.to_owned()));
    include_usage(&mut call);
    let chunks = mock_chunks(harness.target().call(call, None).await.unwrap());
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].model, "claude-3-5-sonnet-20241022");
    assert_eq!(chunks[1].model, model);
    assert_eq!(chunks[2].model, model);
    assert!(chunks.iter().all(|chunk| {
        let hidden = &chunk.hidden_params;
        hidden["custom_llm_provider"].as_str() == Some("anthropic")
            && hidden["api_base"].as_str() == Some("")
            && hidden["model_id"] == JsonValue::Null
    }));
}
#[tokio::test]
async fn mock_without_id_uses_target_ids() {
    let harness = Harness::new();
    let raw = r#"{"object":"chat.completion.chunk","choices":[{"delta":{"content":"hi"}}]}"#;
    let call = supplied_request(json(raw));
    let result = harness.target().call(call, None).await.unwrap();
    let encoded = serde_json::to_value(stream_chunks(result, true)).unwrap();
    let chunks: Vec<StreamChunk> = serde_json::from_value(encoded).unwrap();
    assert_eq!(chunks.len(), 2);
    assert!(chunks.iter().all(|chunk| chunk.id == "chatcmpl-call-1"));
}
#[rstest]
#[tokio::test]
async fn usage_rebuilds_the_delta_with_provider(#[values(true, false)] sync: bool) {
    let mut harness = Harness::new();
    harness.metadata = FakeMetadata::resolving("claude-3-5-sonnet-20241022");
    harness.metadata.resolved_provider = Some("anthropic");
    let model = "anthropic/claude-3-5-sonnet-20241022";
    let mut call = usage_request(r#"[{"index":0,"delta":{"content":"hi"}}]"#);
    call.insert(String::from("model"), Json::Text(model.to_owned()));
    let info = json(r#"{"id":"east","model_response":{"id":"unrelated"}}"#);
    call.insert(String::from("model_info"), info);
    let chunks = mock_chunks(call_mock(&harness, call, sync).await.unwrap());
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].choices[0].delta.content.as_deref(), Some("hi"));
    assert!(chunks.iter().all(|chunk| chunk.model == model));
    let usage = chunks[2].usage.as_ref().unwrap();
    assert_eq!(usage.prompt_tokens, 21);
    assert_eq!(usage.completion_tokens, 1);
    assert_eq!(usage.total_tokens, 22);
    assert!(chunks.iter().all(|chunk| {
        let hidden = &chunk.hidden_params;
        hidden["model_id"].as_str() == Some("east")
            && hidden["custom_llm_provider"].as_str() == Some("anthropic")
    }));
}
#[tokio::test]
async fn stripped_metadata_and_reported_cost_survive() {
    let harness = Harness::new();
    let mut call = supplied_request(json(
        r#"{
        "object":"chat.completion.chunk","id":"sample","choices":[],
        "provider_specific_fields":{"tag":"x"},
        "usage":{"prompt_tokens":21,"completion_tokens":13,"total_tokens":34,"cost":0.25}
    }"#,
    ));
    include_usage(&mut call);
    let chunks = mock_chunks(harness.target().call(call, None).await.unwrap());
    assert_eq!(chunks.len(), 3);
    let fields = chunks[0].provider_specific_fields.as_ref().unwrap();
    assert_eq!(fields["tag"].as_str(), Some("x"));
    assert_eq!(chunks[0].choices, [StreamChoice::default()]);
    assert!(chunks[0].usage.is_none());
    assert_eq!(chunks[1].choices[0].finish_reason.as_deref(), Some("stop"));
    check_cost(&chunks[2], 25, 2);
}
#[tokio::test]
async fn priority_tier_is_priced_and_stamped() {
    let harness = Harness::new();
    let mut call = supplied_request(json(
        r#"{
        "object":"chat.completion.chunk","id":"sample","service_tier":"priority",
        "choices":[{"delta":{"content":"hello","reasoning_items":[{"id":"a"}]}}]
    }"#,
    ));
    include_usage(&mut call);
    let chunks = mock_chunks(harness.target().call(call, None).await.unwrap());
    let delta = &chunks[0].choices[0].delta;
    assert!(delta.extra.contains_key("reasoning_items"));
    assert_eq!(chunks[0].extra["service_tier"].as_str(), Some("priority"));
    assert!(!chunks[1].extra.contains_key("service_tier"));
    assert_eq!(chunks[2].extra["service_tier"].as_str(), Some("priority"));
    check_cost(&chunks[2], 51, 6);
}
#[tokio::test]
async fn supplied_reasoning_follows_the_merge_setting() {
    let harness = Harness::new();
    let mut call = supplied_request(json(
        r#"{
        "object":"chat.completion.chunk","id":"sample",
        "choices":[{"delta":{"reasoning_content":"think"}}]
    }"#,
    ));
    let separate = mock_chunks(harness.target().call(call.clone(), None).await.unwrap());
    let reasoning = &separate[0].choices[0].delta;
    assert_eq!(reasoning.reasoning_content.as_deref(), Some("think"));
    let merge = String::from("merge_reasoning_content_in_choices");
    call.insert(merge, Json::Bool(true));
    let merged = mock_chunks(harness.target().call(call, None).await.unwrap());
    let delta = &merged[0].choices[0].delta;
    assert_eq!(delta.content.as_deref(), Some("<think>think"));
    assert_eq!(delta.reasoning_content, None);
}
#[rstest]
#[case::bytes("\u{e9}".repeat(512), 'x')]
#[case::segments("a/".repeat(31), '/')]
#[tokio::test]
async fn base_model_limits_are_inclusive(#[case] base: String, #[case] extra: char) {
    let harness = Harness::new();
    let mut call = usage_request(r#"[{"delta":{"content":"hi"}}]"#);
    let over = format!("{base}{extra}");
    call.insert("base_model".to_owned(), Json::Text(base));
    harness.target().call(call.clone(), None).await.unwrap();
    call.insert("base_model".to_owned(), Json::Text(over));
    let rejected = request::validate_mock(&call, harness.stream_bytes).unwrap_err();
    assert!(matches!(
        rejected,
        CompletionCallError::Request(BillingModel(_))
    ));
    let error = harness.target().call(call, None).await.unwrap_err();
    assert_eq!(class_status(&error.class), Some(400));
    assert!(class_message(&error.class).contains("base_model"));
}
#[rstest]
#[tokio::test]
async fn supplied_chunk_byte_limit_is_inclusive(
    #[values(true, false)] sync: bool,
    #[values("mock_response", "model_info")] field: &str,
) {
    let mut harness = Harness::new();
    let mut call = many_choices(1);
    if field == "model_info" {
        let sibling = "x".repeat(512);
        call.extend(request(&format!(
            r#"{{"model_info":{{"id":"east","extra":"{sibling}"}}}}"#
        )));
    }
    harness.stream_bytes = serde_json::to_vec(&call[field]).unwrap().len();
    call_mock(&harness, call.clone(), sync).await.unwrap();
    harness.stream_bytes = harness.stream_bytes.checked_sub(1).unwrap();
    let error = call_mock(&harness, call, sync).await.unwrap_err();
    assert_eq!(class_status(&error.class), Some(400));
    assert!(class_message(&error.class).contains("byte limit"));
}
fn tier_bytes(bytes: usize) -> Json {
    let empty = r#"[{"input_cost_per_token":""}]"#;
    let rate = "0".repeat(bytes.checked_sub(empty.len()).unwrap());
    json(&format!(r#"[{{"input_cost_per_token":"{rate}"}}]"#))
}
#[rstest]
#[case::count(Json::List(vec![json("{}"); 128]), Json::List(vec![json("{}"); 129]), 100_000)]
#[case::bytes(tier_bytes(0x0001_0000), tier_bytes(0x0001_0001), 100_000)]
#[case::stream_limit(tier_bytes(512), tier_bytes(513), 512)]
fn mock_tier_limits_are_inclusive(
    #[case] at_limit: Json,
    #[case] over: Json,
    #[case] bytes: usize,
    #[values(true, false)] deployment: bool,
) {
    let validate = |tiers| {
        let mut call = sentinel_request();
        let rates = RequestMap::from([("tiered_pricing".to_owned(), tiers)]);
        if deployment {
            call.insert("model_info".to_owned(), Json::Object(rates));
            let limit = bytes.saturating_add(r#"{"tiered_pricing":}"#.len());
            return request::validate_mock(&call, limit);
        }
        call.extend(rates);
        request::validate_mock(&call, bytes)
    };
    validate(at_limit).unwrap();
    let error = validate(over).unwrap_err();
    assert!(error.to_string().contains("mock_response byte limit"));
}
fn many_choices(count: usize) -> RequestMap {
    let mut fields = request(r#"{"id":"sample","object":"chat.completion.chunk"}"#);
    let choice = json(r#"{"delta":{"content":"hi"}}"#);
    fields.insert(String::from("choices"), Json::List(vec![choice; count]));
    supplied_request(Json::Object(fields))
}
#[rstest]
#[tokio::test]
async fn supplied_chunk_choice_limit_is_inclusive(#[values(true, false)] sync: bool) {
    let harness = Harness::new();
    let chunks = mock_chunks(call_mock(&harness, many_choices(128), sync).await.unwrap());
    assert_eq!(chunks[0].choices.len(), 128);
    let first = &chunks[0].choices[0].delta;
    assert_eq!(first.role.as_deref(), Some("assistant"));
    assert_eq!(chunks[0].choices[1].delta.role, None);
    let oversized = many_choices(129);
    let error = call_mock(&harness, oversized, sync).await.unwrap_err();
    assert_eq!(class_status(&error.class), Some(400));
    assert!(class_message(&error.class).contains("129 choices"));
}
#[rstest]
#[case::choices(129, 100_000, "129 choices")]
#[case::outer_choices(129, 8, "129 choices")]
#[case::outer_bytes(1, 8, "byte limit")]
#[tokio::test]
async fn oversized_mock_precedes_preparation(
    #[values(true, false)] sync: bool,
    #[case] choices: usize,
    #[case] limit: usize,
    #[values(None, Some(Json::Bool(true)))] model: Option<Json>,
    #[case] message: &str,
) {
    let mut harness = Harness::new();
    harness.stream_bytes = limit;
    let mut call = many_choices(choices);
    if limit == 8 {
        let mut body = request(r#"{"model_response_stream":{},"outer":"oversized"}"#);
        let items = vec![json("{}"); choices];
        body.insert("choices".to_owned(), Json::List(items));
        call.insert(String::from("mock_response"), Json::Object(body));
    }
    call.shift_remove("model");
    if let Some(value) = model {
        call.insert(String::from("model"), value);
    }
    let error = call_mock(&harness, call, sync).await.unwrap_err();
    assert_eq!(class_status(&error.class), Some(400));
    assert!(class_message(&error.class).contains(message));
}
#[rstest]
#[tokio::test]
async fn nonstream_mapping_uses_the_mock_decoder(#[values(true, false)] sync: bool) {
    let mut harness = Harness::new();
    harness.stream_bytes = 1;
    let raw = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"stream":false,"mock_response":{"object":"chat.completion.chunk","model":"custom","choices":[]}}"#;
    let result = call_mock(&harness, request(raw), sync).await.unwrap();
    let answer = body_text(&result).unwrap();
    assert_eq!(dig(answer, &["model"]), Some(&json(r#""custom""#)));
    let object = json(r#""chat.completion""#);
    assert_eq!(dig(answer, &["object"]), Some(&object));
    assert!(answer_choices(answer).is_empty());
    let mut list = sentinel_request();
    list.insert("stream".to_owned(), Json::Bool(false));
    let failure = call_mock(&harness, list, sync).await.unwrap_err();
    assert!(class_message(&failure.class).contains("mock_response"));
}
#[rstest]
#[case::marker(r#"{"model_response_stream":{"choices":[]},"id":"sample","model":"custom"}"#)]
#[case::ordinary(r#"{"usage":{"cost":0.25,"prompt_tokens_details":{"cached_tokens":3}},"choices":[{"message":{"content":"done","reasoning_content":"think","annotations":[{"type":"url_citation"}]}}]}"#)]
#[tokio::test]
async fn finished_dictionary_streams_as_a_response(#[case] input: &str) {
    let harness = Harness::new();
    let mut call = sentinel_request();
    let data = json(input);
    call.insert("mock_response".to_owned(), data.clone());
    let result = harness.target().call(call, None).await.unwrap();
    assert_eq!(body_text(&result), Some(&data));
}
#[tokio::test]
async fn streaming_text_sentinel_is_still_rate_limited() {
    let harness = Harness::new();
    let raw = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"stream":true,"mock_response":"litellm.RateLimitError"}"#;
    let call = request(raw);
    let error = harness.target().call(call, None).await.unwrap_err();
    assert_eq!(class_status(&error.class), Some(429));
}
#[tokio::test]
async fn target_palm_raises_its_value_error() {
    let harness = Harness::new();
    let target = harness.target();
    let mut call = prepared_call("palm");
    call.custom_llm_provider = Some(String::from("palm"));
    let run = Box::pin(target.run(PreparedCompletion::Dispatch(call), &target, false, None));
    let error = run.await.unwrap_err();
    assert!(matches!(&error, CompletionCallError::Palm));
    let mapped = into_call_error(&error, "palm", "", &target.redactor);
    let text = mapped.to_string();
    assert!(text.contains("Palm was decommi\u{73}ioned on October 2024"));
}
#[tokio::test]
async fn target_mcp_loop_without_a_runner_fails_by_name() {
    let harness = Harness::new();
    let target = harness.target();
    let prepared = PreparedCompletion::McpLoop(PreparedCall::default());
    let run = Box::pin(target.run(prepared, &target, false, None));
    let error = run.await.unwrap_err();
    assert!(matches!(&error, CompletionCallError::NoMcpLoop));
}
#[tokio::test]
async fn target_responses_bridge_reaches_the_responses_entry() {
    let harness = Harness::new();
    let target = harness.target();
    let prepared = PreparedCompletion::ResponsesBridge(PreparedCall::default());
    let run = Box::pin(target.run(prepared, &target, false, None));
    let error = run.await.unwrap_err();
    let CompletionCallError::Dispatch(DispatchError::NotBuilt { entry }) = error else {
        panic!("the bridge goes to the responses entry");
    };
    assert_eq!(entry, "responses");
}
#[tokio::test]
async fn target_prepared_timeout_bounds_the_call() {
    let harness = Harness::new();
    let target = harness.target();
    let mut call = prepared_call("gpt-4o");
    call.timeout = Some(PreparedTimeout::Seconds(0.0));
    let run = Box::pin(target.run(PreparedCompletion::Dispatch(call), &target, false, None));
    let error = run.await.unwrap_err();
    assert!(matches!(
        error,
        CompletionCallError::Dispatch(DispatchError::DeadlineExpired { .. })
    ));
}
#[test]
fn target_timeout_forms_map_to_one_deadline() {
    let seconds = request::timeout_duration(&PreparedTimeout::Seconds(2.5));
    assert_eq!(seconds, Some(Duration::from_millis(2_500)));
    let phases = PreparedTimeout::Phases(PreparedTimeoutPhases {
        connect: Some(1.0_f64),
        read: Some(2.0_f64),
        write: None,
        pool: Some(0.5_f64),
    });
    let combined = request::timeout_duration(&phases);
    assert_eq!(combined, Some(Duration::from_millis(3_500)));
    let absent = PreparedTimeout::Phases(PreparedTimeoutPhases {
        connect: None,
        read: None,
        write: None,
        pool: None,
    });
    assert_eq!(request::timeout_duration(&absent), None);
}
#[rstest]
#[case::negative(-1.0_f64)]
#[case::infinite(f64::INFINITY)]
fn invalid_timeout_seconds_have_no_deadline(#[case] value: f64) {
    let timeout = PreparedTimeout::Seconds(value);
    assert_eq!(request::timeout_duration(&timeout), None);
}
#[tokio::test]
async fn target_stream_over_the_body_limit_fails_typed() {
    let frame = "data: {\"id\":\"chunk-1\"}\n\n";
    let mut fits = Harness::new();
    fits.chat.streams(&[frame]);
    fits.stream_bytes = frame.len();
    let fitting = fits.target();
    let prepared = PreparedCompletion::Dispatch(streaming_call());
    let run = Box::pin(fitting.run(prepared, &fitting, false, None));
    let outcome = run.await.unwrap();
    assert_eq!(stream_chunks(outcome, false).len(), 1);
    let mut over = Harness::new();
    over.chat.streams(&[frame]);
    let room = frame.len().saturating_sub(1);
    over.stream_bytes = room;
    let bounded = over.target();
    let oversized = PreparedCompletion::Dispatch(streaming_call());
    let attempt = Box::pin(bounded.run(oversized, &bounded, false, None));
    let error = attempt.await.unwrap_err();
    assert!(matches!(
        error,
        CompletionCallError::Http(HttpError::TooLarge { limit }) if limit == room
    ));
}
