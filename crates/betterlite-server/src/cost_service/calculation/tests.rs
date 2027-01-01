#![cfg(test)]

use std::collections::BTreeMap;
use std::str::FromStr as _;

use async_trait::async_trait;
use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_core::cost::call_price::policy::{
    CharacterPriceRequest, ProviderPricePolicy as _, RerankPriceRequest, TokenPriceRequest,
    VertexRoute,
};
use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_core::cost::recording::answer_parts::{answer_kind, answer_view};
use betterlite_core::cost::recording::breakdown::CalculatedCost;
use betterlite_core::cost::recording::{CostCalculation as _, CostRequest, PortFailure};
use betterlite_core::cost::special::request::LoggingView;
use betterlite_core::routes::CallType;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::decisions::Json;
use betterlite_models::price_lookup::PriceRecord;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_models::token_cost::prompt_overlap::PromptExtras;
use betterlite_openai::api::rerank_contracts::records::RerankBilledUnits;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_tokenizer::count::error::CountError;
use chrono::DateTime;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use serde::Deserialize as _;
use serde::de::value::{Error as ParseError, StrDeserializer};

use super::ServiceCost;
use crate::cost_estimate_route::testing::service_from;
use crate::cost_service::CostService;
use betterlite_provider::pricing::ProviderPricing;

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

struct Case<'fixture> {
    model: &'fixture str,
    call_type: &'fixture str,
    answer: &'fixture str,
    prompt: &'fixture str,
    cache_hit: Option<bool>,
    provider: Option<&'fixture str>,
    tools: Option<&'fixture str>,
}

impl<'fixture> Case<'fixture> {
    fn new(model: &'fixture str, call_type: &'fixture str, answer: &'fixture str) -> Self {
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

fn parse_tools(call: &Case<'_>) -> IndexMap<String, Json> {
    call.tools.map_or_else(IndexMap::new, |text| {
        serde_json::from_str(text).expect("the tools are JSON")
    })
}

async fn charge(
    service: &CostService<ProviderFormulas>,
    call: &Case<'_>,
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
    let mut call = Case::new(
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
    let mut call = Case::new(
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
    let mut call = Case::new(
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
    let mut call = Case::new(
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
    let mut call = Case::new(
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
    let mut call = Case::new(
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
    let mut call = Case::new(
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
    let mut call = Case::new(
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
    let mut call = Case::new(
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
    let mut call = Case::new(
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
    let mut call = Case::new(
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
    let mut call = Case::new(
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
    let mut call = Case::new(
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
    let mut call = Case::new(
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

#[test]
fn service_cost_native_policy_delegates_vertex_routes() {
    let catalog = BundledCatalog::default().get();
    let pricing = ProviderPricing;
    assert_eq!(
        pricing
            .vertex_route("gemini-2.0-flash", CallType::Completion, &catalog)
            .expect("gemini is priced"),
        VertexRoute::Token
    );
    assert_eq!(
        pricing
            .vertex_route("chirp", CallType::Embedding, &catalog)
            .expect("chirp embedding is priced"),
        VertexRoute::Token
    );
    assert_eq!(
        pricing
            .vertex_route("chirp", CallType::Completion, &catalog)
            .expect("chirp speech is priced"),
        VertexRoute::Character
    );
}

#[test]
fn service_cost_native_policy_delegates_token_and_character_cost() {
    let usage = CostUsage {
        prompt_tokens: 1000,
        completion_tokens: 500,
        total_tokens: 1500,
        prompt_details: None,
        completion_details: None,
        cache_read_tokens: None,
        numeric_extras: BTreeMap::new(),
    };
    let token = TokenPriceRequest {
        catalog: &BundledCatalog::default().get(),
        moment: DateTime::UNIX_EPOCH,
        database: &TimeZoneDatabase::none(),
        provider: "vertex_ai",
        model: "gemini-2.0-flash",
        usage: &usage,
        prompt_extras: &PromptExtras::default(),
        service_tier: None,
        vertex_location: None,
    };
    let token_cost = ProviderPricing.token_cost(&token).unwrap();
    assert_eq!(token_cost.prompt_cost, dec("0.00015"));
    assert_eq!(token_cost.completion_cost, dec("0.0003"));
    let character = CharacterPriceRequest {
        catalog: &BundledCatalog::default().get(),
        moment: DateTime::UNIX_EPOCH,
        database: &TimeZoneDatabase::none(),
        provider: "vertex_ai",
        model: "chirp",
        prompt_characters: Some(1000),
        completion_characters: Some(2000),
        usage: &usage,
        prompt_extras: &PromptExtras::default(),
        service_tier: None,
        vertex_location: None,
    };
    let char_cost = ProviderPricing.character_cost(&character).unwrap();
    assert_eq!(char_cost.prompt_cost, dec("0.03"));
    assert_eq!(char_cost.completion_cost, dec("0"));
}

fn price_record(json: &str) -> PriceRecord {
    serde_json::from_str(json).expect("the price record is JSON")
}

fn rerank_price(
    provider: &str,
    billed_units: Option<&RerankBilledUnits>,
    model_info: Option<&PriceRecord>,
) -> GenericCostResult {
    let request = RerankPriceRequest {
        provider,
        model: "rerank-model",
        billed_units,
        model_info,
    };
    ProviderPricing
        .rerank_cost(&request)
        .expect("the rerank cost prices")
}

#[test]
fn service_cost_native_policy_prices_rerank_search_units() {
    let record = price_record(r#"{"input_cost_per_query": 0.002, "input_cost_per_token": 0.5}"#);
    let units = RerankBilledUnits {
        search_units: Some(Some(2)),
        total_tokens: Some(Some(100)),
    };
    let cost = rerank_price("cohere", Some(&units), Some(&record));
    assert_eq!(cost.prompt_cost, dec("0.004"));
    assert_eq!(cost.completion_cost, dec("0"));
    let missing_units = RerankBilledUnits::default();
    let unpriced = rerank_price("cohere", Some(&missing_units), Some(&record));
    assert_eq!(unpriced.prompt_cost, dec("0"));
    let no_units = rerank_price("cohere", None, Some(&record));
    assert_eq!(no_units.prompt_cost, dec("0"));
}

fn assert_unpriced_rerank(shape: &str) {
    let units = RerankBilledUnits {
        search_units: Some(Some(3)),
        total_tokens: None,
    };
    let record = price_record(shape);
    let cost = rerank_price("cohere", Some(&units), Some(&record));
    assert_eq!(cost.prompt_cost, dec("0"), "{shape}");
}

#[test]
fn service_cost_native_policy_reads_every_rerank_rate_shape() {
    let units = RerankBilledUnits {
        search_units: Some(Some(3)),
        total_tokens: None,
    };
    let flag = price_record(r#"{"input_cost_per_query": true}"#);
    assert_eq!(
        rerank_price("cohere", Some(&units), Some(&flag)).prompt_cost,
        dec("3")
    );
    assert_unpriced_rerank(r#"{"input_cost_per_query": "0.5"}"#);
    assert_unpriced_rerank(r#"{"input_cost_per_query": []}"#);
    assert_unpriced_rerank(r#"{"input_cost_per_query": {}}"#);
    assert_unpriced_rerank(r#"{"input_cost_per_query": null}"#);
    assert_unpriced_rerank("{}");
    let missing = rerank_price("cohere", Some(&units), None);
    assert_eq!(missing.prompt_cost, dec("0"));
}

#[test]
fn service_cost_native_policy_prices_jina_rerank_total_tokens() {
    let record = price_record(r#"{"input_cost_per_token": 0.0001, "input_cost_per_query": 9.0}"#);
    let units = RerankBilledUnits {
        search_units: Some(Some(7)),
        total_tokens: Some(Some(100)),
    };
    let cost = rerank_price("jina_ai", Some(&units), Some(&record));
    assert_eq!(cost.prompt_cost, dec("0.01"));
    assert_eq!(cost.completion_cost, dec("0"));
    let unpriced_units = RerankBilledUnits {
        search_units: Some(Some(7)),
        total_tokens: None,
    };
    let unpriced = rerank_price("jina_ai", Some(&unpriced_units), Some(&record));
    assert_eq!(unpriced.prompt_cost, dec("0"));
    let query_only = price_record(r#"{"input_cost_per_query": 9.0}"#);
    let no_rate = rerank_price("jina_ai", Some(&units), Some(&query_only));
    assert_eq!(no_rate.prompt_cost, dec("0"));
}

#[test]
fn service_cost_native_policy_prices_voyage_rerank_total_tokens() {
    let record = price_record(r#"{"input_cost_per_token": 0.0001, "input_cost_per_query": 9.0}"#);
    let units = RerankBilledUnits {
        search_units: Some(Some(7)),
        total_tokens: Some(Some(50)),
    };
    let cost = rerank_price("voyage", Some(&units), Some(&record));
    assert_eq!(cost.prompt_cost, dec("0.005"));
    assert_eq!(cost.completion_cost, dec("0"));
    let unpriced_units = RerankBilledUnits {
        search_units: Some(Some(7)),
        total_tokens: None,
    };
    let unpriced = rerank_price("voyage", Some(&unpriced_units), Some(&record));
    assert_eq!(unpriced.prompt_cost, dec("0"));
    let query_only = price_record(r#"{"input_cost_per_query": 9.0}"#);
    let no_rate = rerank_price("voyage", Some(&units), Some(&query_only));
    assert_eq!(no_rate.prompt_cost, dec("0"));
}

#[test]
fn service_cost_native_policy_treats_false_and_unreadable_rerank_rates_as_unpriced() {
    let units = RerankBilledUnits {
        search_units: Some(Some(3)),
        total_tokens: Some(Some(100)),
    };
    let disabled = price_record(r#"{"input_cost_per_query": false}"#);
    assert_eq!(
        rerank_price("cohere", Some(&units), Some(&disabled)).prompt_cost,
        dec("0")
    );
    let unreadable = price_record(r#"{"input_cost_per_query": 1e300}"#);
    let request = RerankPriceRequest {
        provider: "cohere",
        model: "rerank-model",
        billed_units: Some(&units),
        model_info: Some(&unreadable),
    };
    let error = ProviderPricing
        .rerank_cost(&request)
        .expect_err("an unreadable rate fails the price");
    assert!(matches!(error, PolicyError::InvalidPrice(_)));
}

fn assert_overflowing_rerank(provider: &str, shape: &str) {
    let units = RerankBilledUnits {
        search_units: Some(Some(100)),
        total_tokens: Some(Some(100)),
    };
    let record = price_record(shape);
    let request = RerankPriceRequest {
        provider,
        model: "rerank-model",
        billed_units: Some(&units),
        model_info: Some(&record),
    };
    let error = ProviderPricing
        .rerank_cost(&request)
        .expect_err("an overflowing rerank price fails");
    assert!(matches!(error, PolicyError::Overflow));
}

#[test]
fn service_cost_native_policy_rejects_overflowing_rerank_rates() {
    assert_overflowing_rerank("cohere", r#"{"input_cost_per_query": 1e28}"#);
    assert_overflowing_rerank("jina_ai", r#"{"input_cost_per_token": 1e28}"#);
    assert_overflowing_rerank("voyage", r#"{"input_cost_per_token": 1e28}"#);
}
