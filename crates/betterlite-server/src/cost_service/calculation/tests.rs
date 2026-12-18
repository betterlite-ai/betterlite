#![cfg(test)]

use std::str::FromStr as _;

use async_trait::async_trait;
use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_core::cost::recording::answer_parts::{answer_kind, answer_view};
use betterlite_core::cost::recording::breakdown::CalculatedCost;
use betterlite_core::cost::recording::{CostCalculation as _, CostRequest, PortFailure};
use betterlite_core::cost::special::request::LoggingView;
use betterlite_core::routes::CallType;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_tokenizer::count::error::CountError;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::Deserialize as _;
use serde::de::value::{Error as ParseError, StrDeserializer};

use super::ServiceCost;
use crate::cost_estimate_route::testing::service_from;
use crate::cost_service::CostService;

const TOKEN_COUNT: usize = 7;

struct FixedCounter;

#[async_trait]
impl BillingTokenCounter for FixedCounter {
    async fn count_messages(&self, _model: &str, _messages: &[Json]) -> Result<usize, CountError> {
        Ok(TOKEN_COUNT)
    }

    async fn count_text(&self, _model: &str, _text: &str) -> Result<usize, CountError> {
        Ok(TOKEN_COUNT)
    }
}

const COUNTER: FixedCounter = FixedCounter;

struct Call<'a> {
    model: &'a str,
    call_type: &'a str,
    answer: &'a str,
    prompt: &'a str,
    cache_hit: Option<bool>,
    provider: Option<&'a str>,
    tools: Option<&'a str>,
}

impl<'a> Call<'a> {
    fn new(model: &'a str, call_type: &'a str, answer: &'a str) -> Self {
        Self {
            model,
            call_type,
            answer,
            prompt: "",
            cache_hit: None,
            provider: None,
            tools: None,
        }
    }
}

fn dec(text: &str) -> Decimal {
    Decimal::from_str(text).expect("the fixture is a decimal")
}

fn bundled_service() -> CostService<ProviderFormulas> {
    let asset = (BundledCatalog::default().asset)().expect("the bundled catalog is readable");
    service_from(&asset).expect("the bundled catalog parses")
}

fn parse_tools(call: &Call<'_>) -> IndexMap<String, Json> {
    match call.tools {
        Some(text) => serde_json::from_str(text).expect("the tools are JSON"),
        None => IndexMap::new(),
    }
}

async fn charge(
    service: &CostService<ProviderFormulas>,
    call: &Call<'_>,
) -> Result<CalculatedCost, PortFailure> {
    let answer: Json = serde_json::from_str(call.answer).expect("the answer is JSON");
    let call_type = CallType::deserialize(StrDeserializer::<ParseError>::new(call.call_type))
        .expect("the call type is known");
    let view = answer_view(answer_kind(call_type), &answer).expect("the answer parses");
    let optional_params = IndexMap::new();
    let tools = parse_tools(call);
    let request = CostRequest {
        model: call.model,
        cache_hit: call.cache_hit,
        custom_llm_provider: call.provider,
        base_model: None,
        call_type: call.call_type,
        optional_params: &optional_params,
        custom_pricing: false,
        prompt: call.prompt,
        standard_built_in_tools_params: &tools,
        router_model_id: None,
        data_residency: None,
        vertex_location: None,
        region_name: None,
        body: Some(&answer),
        logging: LoggingView {
            model: None,
            params: None,
            timing: None,
        },
        response: &view,
    };
    let calculator = ServiceCost {
        service,
        counter: &COUNTER,
    };
    calculator.calculate(&request).await
}

#[tokio::test]
async fn service_cost_gpt_4o_chat_usage_costs_and_breaks_down() {
    let service = bundled_service();
    let mut call = Call::new(
        "gpt-4o",
        "completion",
        r#"{"id":"chatcmpl-1","created":1700000000,"model":"gpt-4o","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"hi"}}],"usage":{"prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500},"_hidden_params":{}}"#,
    );
    call.provider = Some("openai");
    let charged = charge(&service, &call)
        .await
        .expect("the chat usage is priced");
    assert_eq!(charged.amount, dec("0.0075"));
    let breakdown = charged
        .breakdown
        .expect("the chat charge captures a breakdown");
    assert_eq!(breakdown.input_cost, dec("0.0025"));
    assert_eq!(breakdown.output_cost, dec("0.005"));
    assert_eq!(breakdown.total_cost, dec("0.0075"));
    assert_eq!(breakdown.tool_usage_cost, dec("0"));
    assert_eq!(breakdown.original_cost, Some(dec("0.0075")));
}

#[tokio::test]
async fn service_cost_gpt_4o_chat_prices_web_search_tool() {
    let service = bundled_service();
    let mut call = Call::new(
        "gpt-4o-search-preview",
        "completion",
        r#"{"id":"chatcmpl-search","created":1700000000,"model":"gpt-4o-search-preview","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"answer","annotations":[{"type":"url_citation","url_citation":{"url":"https://example.invalid","title":"Example","start_index":0,"end_index":6}}]}}],"usage":{"prompt_tokens":100,"completion_tokens":20,"total_tokens":120},"_hidden_params":{}}"#,
    );
    call.provider = Some("openai");
    call.tools = Some(r#"{"web_search_options":{"search_context_size":"high"}}"#);
    let charged = charge(&service, &call)
        .await
        .expect("the web search chat is priced");
    assert_eq!(charged.amount, dec("0.02545"));
}

#[tokio::test]
async fn service_cost_azure_dall_e_3_prices_pixels_per_data_item() {
    let service = bundled_service();
    let mut call = Call::new(
        "azure/standard/1024-x-1024/dall-e-3",
        "image_generation",
        r#"{"created":1700000000,"data":[{"url":"https://example.invalid/1.png"},{"url":"https://example.invalid/2.png"}],"size":"1024x1024","quality":"standard","_hidden_params":{}}"#,
    );
    call.provider = Some("azure");
    let charged = charge(&service, &call)
        .await
        .expect("the azure image is priced");
    assert_eq!(charged.amount, dec("0.0799998476288"));
}

#[tokio::test]
async fn service_cost_gpt_image_1_prices_token_usage() {
    let service = bundled_service();
    let mut call = Call::new(
        "gpt-image-1",
        "image_generation",
        r#"{"created":1700000000,"data":[{"url":"https://example.invalid/image.png"}],"size":"1024x1024","quality":"high","usage":{"input_tokens":11,"input_tokens_details":{"text_tokens":8,"image_tokens":3},"output_tokens":5,"total_tokens":16},"_hidden_params":{}}"#,
    );
    call.provider = Some("openai");
    let charged = charge(&service, &call)
        .await
        .expect("the image token usage is priced");
    assert_eq!(charged.amount, dec("0.00027"));
}

#[tokio::test]
async fn service_cost_tts_1_prices_input_characters() {
    let service = bundled_service();
    let mut call = Call::new(
        "tts-1",
        "speech",
        r#"{"status":200,"content":[97,98,99],"headers":{"content-type":"audio/mpeg"},"_hidden_params":{}}"#,
    );
    call.provider = Some("openai");
    call.prompt = "Hello from betterlite";
    let charged = charge(&service, &call)
        .await
        .expect("the speech characters are priced");
    assert_eq!(charged.amount, dec("0.000285"));
}

#[tokio::test]
async fn service_cost_tts_1_ignores_provider_cost_header() {
    let service = bundled_service();
    let mut call = Call::new(
        "tts-1",
        "speech",
        r#"{"status":200,"content":[97,98,99],"headers":{"content-type":"audio/mpeg"},"_hidden_params":{"additional_headers":{"llm_provider-x-litellm-response-cost":7.5}}}"#,
    );
    call.provider = Some("openai");
    call.prompt = "Hello from betterlite";
    let charged = charge(&service, &call)
        .await
        .expect("the speech characters are priced");
    assert_eq!(charged.amount, dec("0.000285"));
}

#[tokio::test]
async fn service_cost_whisper_1_prices_hidden_duration() {
    let service = bundled_service();
    let mut call = Call::new(
        "whisper-1",
        "transcription",
        r#"{"text":"transcribed","duration":12.5,"usage":null,"_hidden_params":{"audio_transcription_duration":60.0}}"#,
    );
    call.provider = Some("openai");
    let charged = charge(&service, &call)
        .await
        .expect("the hidden duration is priced");
    assert_eq!(charged.amount, dec("0.006"));
}

#[tokio::test]
async fn service_cost_gpt_4o_transcribe_prices_token_usage() {
    let service = bundled_service();
    let mut call = Call::new(
        "gpt-4o-transcribe",
        "transcription",
        r#"{"text":"transcribed","usage":{"type":"tokens","input_tokens":120,"output_tokens":10,"total_tokens":130,"input_token_details":{"audio_tokens":100,"text_tokens":20}},"_hidden_params":{}}"#,
    );
    call.provider = Some("openai");
    let charged = charge(&service, &call)
        .await
        .expect("the transcription token usage is priced");
    assert_eq!(charged.amount, dec("0.0004"));
}

#[tokio::test]
async fn service_cost_rerank_english_v3_prices_search_units() {
    let service = bundled_service();
    let mut call = Call::new(
        "rerank-english-v3.0",
        "rerank",
        r#"{"id":"rerank-1","results":[],"meta":{"billed_units":{"search_units":1}},"_hidden_params":{}}"#,
    );
    call.provider = Some("cohere");
    let charged = charge(&service, &call)
        .await
        .expect("the rerank search unit is priced");
    assert_eq!(charged.amount, dec("0.002"));
}

#[tokio::test]
async fn service_cost_rerank_missing_billed_units_costs_zero() {
    let service = bundled_service();
    let mut call = Call::new(
        "rerank-english-v3.0",
        "rerank",
        r#"{"id":"rerank-1","results":[],"meta":{},"_hidden_params":{}}"#,
    );
    call.provider = Some("cohere");
    let charged = charge(&service, &call)
        .await
        .expect("the rerank without billed units is priced");
    assert_eq!(charged.amount, dec("0"));
}

#[tokio::test]
async fn service_cost_omni_moderation_costs_zero() {
    let service = bundled_service();
    let mut call = Call::new(
        "omni-moderation-latest",
        "moderation",
        r#"{"id":"modr-1","model":"omni-moderation-latest","results":[],"_hidden_params":{}}"#,
    );
    call.provider = Some("openai");
    let charged = charge(&service, &call)
        .await
        .expect("the moderation answer is priced");
    assert_eq!(charged.amount, dec("0"));
}

#[tokio::test]
async fn service_cost_chat_provider_header_wins() {
    let service = bundled_service();
    let mut call = Call::new(
        "gpt-4o",
        "completion",
        r#"{"id":"chatcmpl-1","created":1700000000,"model":"gpt-4o","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"hi"}}],"usage":{"prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500},"_hidden_params":{"additional_headers":{"llm_provider-x-litellm-response-cost":0.5}}}"#,
    );
    call.provider = Some("openai");
    let charged = charge(&service, &call)
        .await
        .expect("the provider cost is used");
    assert_eq!(charged.amount, dec("0.5"));
}

#[tokio::test]
async fn service_cost_cache_hit_costs_zero() {
    let service = bundled_service();
    let mut call = Call::new(
        "gpt-4o",
        "completion",
        r#"{"id":"chatcmpl-1","created":1700000000,"model":"gpt-4o","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"hi"}}],"usage":{"prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500},"_hidden_params":{}}"#,
    );
    call.provider = Some("openai");
    call.cache_hit = Some(true);
    let charged = charge(&service, &call)
        .await
        .expect("a cache hit is priced");
    assert_eq!(charged.amount, dec("0"));
}

#[tokio::test]
async fn service_cost_unmapped_model_returns_port_failure() {
    let service = bundled_service();
    let mut call = Call::new(
        "no-such-priced-model-b10468",
        "completion",
        r#"{"id":"chatcmpl-1","created":1700000000,"model":"no-such-priced-model-b10468","choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15},"_hidden_params":{}}"#,
    );
    call.provider = Some("openai");
    let Err(error) = charge(&service, &call).await else {
        panic!("an unmapped model must fail the charge");
    };
    assert_eq!(
        error.to_string(),
        "the model is not registered in the pricing catalog"
    );
}
