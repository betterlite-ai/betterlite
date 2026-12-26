#![cfg(test)]

use betterlite_models::cost_usage::transcription::TranscriptionUsage;
use betterlite_models::decisions::Json;
use betterlite_models::image_cost::ImageUsageView;
use betterlite_models::tool_signals::counts::count_web_search_calls;
use betterlite_models::tool_signals::response::{
    includes_file_search_call, includes_web_search_call,
};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;

use super::{AnswerParts, AnswerPartsError, answer_kind, answer_view};
use crate::cost::context::response_time::response_time_ms;
use crate::cost::image_dispatch::policy::ImageResponseView;
use crate::cost::prepare::{CompletionBillingInput, ResponseView};
use crate::cost::recording::CostRequest;
use crate::cost::special::request::{HiddenDuration, LoggingView};
use crate::cost::usage::{BillingUsage, ResponseKind};
use crate::routes::CallType;

fn request<'answer>(
    call_type: &'answer str,
    body: &'answer Json,
    response: &'answer ResponseView<'answer>,
    params: &'answer IndexMap<String, Json>,
) -> CostRequest<'answer> {
    let logging = LoggingView {
        model: Some("logged"),
        params: Some(params),
        timing: None,
    };
    CostRequest {
        model: "model",
        call_type,
        body: Some(body),
        response,
        logging,
        cache_hit: Some(false),
        custom_llm_provider: Some("provider"),
        base_model: Some("base"),
        region_name: Some("region"),
        custom_pricing: true,
        prompt: "",
        router_model_id: Some("router"),
        optional_params: params,
        standard_built_in_tools_params: params,
        data_residency: Some("eu"),
        vertex_location: Some("global"),
    }
}

#[rstest]
#[case::chat(CallType::Acompletion, ResponseKind::Chat)]
#[case::text(CallType::TextCompletion, ResponseKind::TextCompletion)]
#[case::embedding(CallType::Aembedding, ResponseKind::Embedding)]
#[case::generate(CallType::ImageGeneration, ResponseKind::Image)]
#[case::edit(CallType::AimageEdit, ResponseKind::Image)]
#[case::voice(CallType::Speech, ResponseKind::Speech)]
#[case::transcribe(CallType::Transcription, ResponseKind::Transcription)]
#[case::rank(CallType::Arerank, ResponseKind::Rerank)]
#[case::responses(CallType::Responses, ResponseKind::Responses)]
#[case::moderation(CallType::Amoderation, ResponseKind::Other)]
fn call_family(#[case] call: CallType, #[case] expected: ResponseKind) {
    assert_eq!(answer_kind(call), expected);
}

#[test]
fn unknown_call_type() {
    let params = IndexMap::new();
    let input = request("invented", &Json::Null, &ResponseView::Other, &params);
    assert!(matches!(
        AnswerParts::read(&input),
        Err(AnswerPartsError::CallType { .. })
    ));
}

#[test]
fn speech_uses_prompt_and_log() {
    let body =
        serde_json::from_str(r#"{"model":"ignored","_hidden_params":{"model_id":"tts"}}"#).unwrap();
    let view = answer_view(answer_kind(CallType::Aspeech), &body).unwrap();
    assert!(matches!(view, ResponseView::Other));
    let params = IndexMap::new();
    let mut input = request("aspeech", &body, &view, &params);
    input.prompt = "hello";
    let parts = AnswerParts::read(&input).unwrap();
    let args = parts.completion_args(&input);
    assert_speech_billing(&args.billing);
    assert_eq!(args.charge.data_residency, Some("eu"));
    assert_eq!(args.charge.vertex_location, Some("global"));
    assert_eq!(args.charge.logging.model, Some("logged"));
    assert_eq!(args.charge.logging.params, Some(&params));
    assert!(args.charge.response.cost_response.is_none());
}

fn assert_speech_billing(billing: &CompletionBillingInput<'_>) {
    assert_eq!(billing.prompt, "hello");
    assert_eq!(billing.model, Some("model"));
    assert_eq!(billing.call_type, Some(CallType::Aspeech));
    assert!(billing.messages.is_empty());
    assert_eq!(billing.completion, "");
    assert_eq!(billing.custom_llm_provider, Some("provider"));
    assert_eq!(billing.region_name, Some("region"));
    assert_eq!(billing.router_model_id, Some("router"));
    assert_eq!(billing.custom_pricing, Some(true));
    assert_eq!(billing.base_model, Some("base"));
    assert!(matches!(billing.response, Some(ResponseView::Other)));
}

#[rstest]
#[case::generate("image_generation")]
#[case::async_generate("aimage_generation")]
#[case::edit("image_edit")]
#[case::async_edit("aimage_edit")]
fn returned_images(#[case] call: &str) {
    let body = serde_json::from_str(r#"{"data":[{},{}],"size":"512x512","quality":"hd"}"#).unwrap();
    let view = answer_view(ResponseKind::Image, &body).unwrap();
    let params = serde_json::from_str(r#"{"size":"1024x1024","quality":"standard"}"#).unwrap();
    let input = request(call, &body, &view, &params);
    let parts = AnswerParts::read(&input).unwrap();
    let args = parts.completion_args(&input);
    let image = args.charge.response.image;
    assert!(image.size.is_none());
    assert!(image.quality.is_none());
    assert!(image.image_count.is_none());
    assert_eq!(args.billing.optional_params, Some(&params));
    let ImageResponseView::Image(found) = image.response else {
        panic!("missing image")
    };
    assert_eq!(found.image_count, 2);
    assert_eq!(found.size.as_deref(), Some("512x512"));
    assert_eq!(found.quality.as_deref(), Some("hd"));
    assert!(found.usage.is_none());
}

#[test]
fn gpt_image_tokens() {
    let body = serde_json::from_str(r#"{"data":[],"size":null,"quality":null,"usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16,"input_tokens_details":{"text_tokens":8},"output_tokens_details":{"image_tokens":5},"completion_tokens_details":{"text_tokens":1}}}"#).unwrap();
    let view = answer_view(ResponseKind::Image, &body).unwrap();
    let params = serde_json::from_str(r#"{"size":"1024x1024","quality":"standard"}"#).unwrap();
    let mut input = request("image_generation", &body, &view, &params);
    input.model = "gpt-image-1";
    let parts = AnswerParts::read(&input).unwrap();
    let args = parts.completion_args(&input);
    let ImageResponseView::Image(image) = args.charge.response.image.response else {
        panic!("missing image")
    };
    assert_eq!(image.image_count, 0);
    assert_eq!(image.size, None);
    assert_eq!(image.quality, None);
    let Some(ImageUsageView::Image(usage)) = &image.usage else {
        panic!("missing image usage")
    };
    assert_eq!(usage.input_tokens, Some(11));
    assert_eq!(usage.output_tokens, Some(5));
    assert_eq!(usage.total_tokens, Some(16));
    let inputs = usage.input_tokens_details.as_ref().unwrap();
    let outputs = usage.output_tokens_details.as_ref().unwrap();
    let completions = usage.completion_tokens_details.as_ref().unwrap();
    assert_eq!(inputs["text_tokens"].get(), "8");
    assert_eq!(outputs["image_tokens"].get(), "5");
    assert_eq!(completions["text_tokens"].get(), "1");
}

#[test]
fn null_image_counters() {
    let body = serde_json::from_str(r#"{"usage":{"input_tokens":null,"output_tokens":null,"total_tokens":null,"input_tokens_details":null,"output_tokens_details":null,"completion_tokens_details":null}}"#).unwrap();
    let view = answer_view(ResponseKind::Image, &body).unwrap();
    let params = IndexMap::new();
    let input = request("image_edit", &body, &view, &params);
    let parts = AnswerParts::read(&input).unwrap();
    let Some(ImageUsageView::Image(usage)) = parts.image.unwrap().usage else {
        panic!("missing image usage")
    };
    assert_eq!(usage.input_tokens, None);
    assert_eq!(usage.output_tokens, None);
    assert_eq!(usage.total_tokens, None);
    assert!(usage.input_tokens_details.is_none());
    assert!(usage.output_tokens_details.is_none());
    assert!(usage.completion_tokens_details.is_none());
}

#[test]
fn chat_usage_on_image() {
    let body = serde_json::from_str(r#"{"usage":{"prompt_tokens":2,"total_tokens":11,"completion_tokens_details":{"image_tokens":7}}}"#).unwrap();
    let view = answer_view(ResponseKind::Image, &body).unwrap();
    let params = IndexMap::new();
    let input = request("image_edit", &body, &view, &params);
    let parts = AnswerParts::read(&input).unwrap();
    let args = parts.completion_args(&input);
    let ImageResponseView::Image(image) = args.charge.response.image.response else {
        panic!("missing edit")
    };
    assert_eq!(image.image_count, 0);
    let Some(ImageUsageView::Chat(usage)) = &image.usage else {
        panic!("missing chat usage")
    };
    assert_eq!(usage.prompt_tokens, 2);
    assert_eq!(usage.completion_details.unwrap().image_tokens, Some(7));
}

#[rstest]
#[case::hidden(
    r#"{"audio_transcription_duration":1.5}"#,
    HiddenDuration::Seconds(Decimal::new(15, 1))
)]
#[case::zero(
    r#"{"audio_transcription_duration":0}"#,
    HiddenDuration::Seconds(Decimal::ZERO)
)]
#[case::null(r#"{"audio_transcription_duration":null}"#, HiddenDuration::Null)]
#[case::body_only("{}", HiddenDuration::Missing)]
fn transcription_seconds(#[case] hidden: &str, #[case] expected: HiddenDuration) {
    let body = serde_json::from_str(&format!(
        r#"{{"_hidden_params":{hidden},"duration":6,"usage":{{"type":"duration","seconds":4}}}}"#
    ))
    .unwrap();
    let view = answer_view(ResponseKind::Transcription, &body).unwrap();
    let params = IndexMap::new();
    let input = request("transcription", &body, &view, &params);
    let parts = AnswerParts::read(&input).unwrap();
    let args = parts.completion_args(&input);
    let duration = args.charge.response.transcription;
    assert_eq!(duration.response_duration, Some(Decimal::from(6_i32)));
    match expected {
        HiddenDuration::Seconds(seconds) => {
            assert!(matches!(duration.hidden, HiddenDuration::Seconds(found) if found == seconds));
        }
        HiddenDuration::Missing => assert!(matches!(duration.hidden, HiddenDuration::Missing)),
        HiddenDuration::Null => assert!(matches!(duration.hidden, HiddenDuration::Null)),
    }
    let Some(ResponseView::Typed(found)) = args.billing.response else {
        panic!("missing transcript")
    };
    assert!(matches!(
        found.usage,
        BillingUsage::Transcription(TranscriptionUsage::Duration { .. })
    ));
}

#[test]
fn transcription_token_details() {
    let body = serde_json::from_str(r#"{"model":"served","service_tier":"default","_hidden_params":{"region_name":"west"},"usage":{"type":"tokens","input_tokens":10,"output_tokens":3,"total_tokens":13,"input_token_details":{"audio_tokens":8,"text_tokens":2}}}"#).unwrap();
    let view = answer_view(ResponseKind::Transcription, &body).unwrap();
    let params = IndexMap::new();
    let input = request("atranscription", &body, &view, &params);
    let parts = AnswerParts::read(&input).unwrap();
    let args = parts.completion_args(&input);
    let Some(ResponseView::Typed(found)) = args.billing.response else {
        panic!("missing transcript")
    };
    assert_eq!(found.model, Some("served"));
    assert_eq!(found.service_tier, Some("default"));
    assert!(found.hidden_params.unwrap().contains_key("region_name"));
    let BillingUsage::Transcription(TranscriptionUsage::Tokens(tokens)) = &found.usage else {
        panic!("missing tokens")
    };
    assert_eq!(tokens.input_token_details.audio_tokens, 8);
    assert_eq!(tokens.output_tokens, 3);
}

#[rstest]
#[case::units(
    r#"{"meta":{"billed_units":{"search_units":4,"total_tokens":22}}}"#,
    Some(4),
    Some(22)
)]
#[case::tokens(r#"{"meta":{"billed_units":{"total_tokens":2}}}"#, None, Some(2))]
#[case::missing("{}", None, None)]
#[case::null_meta(r#"{"meta":null}"#, None, None)]
#[case::zero(
    r#"{"meta":{"billed_units":{"search_units":0,"total_tokens":null}}}"#,
    Some(0),
    None
)]
#[case::null(r#"{"meta":{"billed_units":null}}"#, None, None)]
fn rerank_raw_units(#[case] json: &str, #[case] searches: Option<i64>, #[case] total: Option<i64>) {
    let body = serde_json::from_str(json).unwrap();
    let view = answer_view(ResponseKind::Rerank, &body).unwrap();
    let params = IndexMap::new();
    let input = request("arerank", &body, &view, &params);
    let parts = AnswerParts::read(&input).unwrap();
    let args = parts.completion_args(&input);
    let units = args.charge.response.rerank.unwrap();
    assert_eq!(units.search_units, searches);
    assert_eq!(units.total_tokens, total);
}

#[test]
fn citations_and_tool_params() {
    let body = serde_json::from_str(r#"{"choices":[{"message":{"annotations":[{"type":"url_citation"}]}}],"_response_ms":250,"usage":{"prompt_tokens_details":{"cached_tokens":null},"server_tool_use":{"tool_search_requests":2}}}"#).unwrap();
    let view = answer_view(ResponseKind::Chat, &body).unwrap();
    let params = serde_json::from_str(r#"{"web_search_options":{"search_context_size":"high"},"file_search":{"days":2},"computer_use_usage":{"input_tokens":3,"output_tokens":4},"vector_store_usage":{"storage_gb":1,"days":5},"code_interpreter_sessions":7}"#).unwrap();
    let input = request("completion", &body, &view, &params);
    let parts = AnswerParts::read(&input).unwrap();
    let args = parts.completion_args(&input);
    assert_eq!(
        response_time_ms(args.charge.response.cost_response, None, None).unwrap(),
        Decimal::from(250_i32)
    );
    let tools = args.charge.tools;
    assert!(includes_web_search_call(&tools.response));
    assert!(!includes_file_search_call(&tools.response));
    let usage = tools.response.usage().unwrap();
    assert_eq!(usage.cost.cache_read_tokens, None);
    assert_eq!(usage.server_tool_use.unwrap().tool_search_requests, Some(2));
    let options = tools.params.web_search_options.unwrap();
    assert_eq!(
        options.fields["search_context_size"],
        Json::Text("high".to_owned())
    );
    assert_eq!(
        tools.params.file_search.unwrap().fields["days"],
        serde_json::from_str::<Json>("2").unwrap()
    );
    assert_eq!(tools.params.code_interpreter_sessions, Some(7));
    let tokens = tools.params.computer_use_usage.unwrap();
    assert_eq!(tokens.input_tokens, Some(3));
    assert_eq!(tokens.output_tokens, Some(4));
    let storage = tools.params.vector_store_usage.unwrap();
    assert_eq!(storage.storage_gb, Some(Decimal::ONE));
    assert_eq!(storage.days, Some(Decimal::from(5_i32)));
}

#[test]
fn responses_tool_items() {
    let body = serde_json::from_str(r#"{"usage":{"input_tokens":12,"output_tokens":5,"input_tokens_details":{"cached_tokens":7},"server_tool_use":{"web_search_requests":2}},"output":[{"type":"file_search_call"},{"type":"web_search_call"}],"tool_usage":{"web_search":{"num_requests":3}}}"#).unwrap();
    let view = answer_view(ResponseKind::Responses, &body).unwrap();
    let params = IndexMap::new();
    let input = request("responses", &body, &view, &params);
    let parts = AnswerParts::read(&input).unwrap();
    let response = parts.completion_args(&input).charge.tools.response;
    assert!(includes_web_search_call(&response));
    assert!(includes_file_search_call(&response));
    assert_eq!(count_web_search_calls(&response).unwrap(), 3);
    let usage = response.usage().unwrap();
    assert_eq!(usage.cost.prompt_tokens, 12);
    assert_eq!(usage.cost.completion_tokens, 5);
    assert_eq!(usage.cost.cache_read_tokens, Some(7));
    let server = usage.server_tool_use.unwrap();
    assert_eq!(server.web_search_requests, Some(2));
}

#[test]
fn chat_usage_with_null_details() {
    let body = serde_json::from_str(r#"{"usage":{"prompt_tokens":10,"completion_tokens":4,"prompt_tokens_details":null,"completion_tokens_details":null,"server_tool_use":null,"prompt_cache_hit_tokens":3,"reasoning_tokens":2,"requests":1,"server_side_tool_usage_details":{"web_search_calls":1}}}"#).unwrap();
    let view = answer_view(ResponseKind::Chat, &body).unwrap();
    let params = IndexMap::new();
    let input = request("completion", &body, &view, &params);
    let parts = AnswerParts::read(&input).unwrap();
    let usage = parts.tools.usage().unwrap();
    assert!(includes_web_search_call(&parts.tools));
    assert!(usage.server_tool_use.is_none());
    assert_eq!(usage.cost.cache_read_tokens, Some(3));
    let details = usage.cost.completion_details.unwrap();
    assert_eq!(details.reasoning_tokens, Some(2));
    assert_eq!(usage.cost.numeric_extras["requests"], Decimal::ONE);
}

#[test]
fn body_duration_without_usage() {
    let body = serde_json::from_str(r#"{"duration":60}"#).unwrap();
    let view = answer_view(ResponseKind::Transcription, &body).unwrap();
    let params = IndexMap::new();
    let input = request("transcription", &body, &view, &params);
    let parts = AnswerParts::read(&input).unwrap();
    let args = parts.completion_args(&input);
    let duration = args.charge.response.transcription;
    assert!(matches!(duration.hidden, HiddenDuration::Missing));
    assert_eq!(duration.response_duration, Some(Decimal::from(60_i32)));
    let Some(ResponseView::Typed(found)) = args.billing.response else {
        panic!("missing response")
    };
    assert!(matches!(found.usage, BillingUsage::Absent));
}

#[test]
fn moderation_without_usage() {
    let body = serde_json::from_str(r#"{"results":[]}"#).unwrap();
    let view = answer_view(answer_kind(CallType::Moderation), &body).unwrap();
    let params = IndexMap::new();
    let input = request("moderation", &body, &view, &params);
    let parts = AnswerParts::read(&input).unwrap();
    let args = parts.completion_args(&input);
    assert_eq!(args.billing.call_type, Some(CallType::Moderation));
    let Some(ResponseView::Typed(found)) = args.billing.response else {
        panic!("missing moderation")
    };
    assert_eq!(found.kind, ResponseKind::Other);
    assert!(matches!(found.usage, BillingUsage::Absent));
}
