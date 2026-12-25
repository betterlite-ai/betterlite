#![cfg(test)]

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::Arc;

use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_core::cost::call_price::policy::{
    CharacterPriceRequest, ProviderPricePolicy as _, TokenPriceRequest, VertexRoute,
};
use betterlite_core::routes::CallType;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog, UnknownFields};
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::price_lookup::PriceLookup as _;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_models::token_cost::prompt_overlap::PromptExtras;

use super::{GoogleLookup, call_type_name};
use crate::pricing::ProviderPricing;

fn cost_usage(prompt_tokens: i64, completion_tokens: i64) -> CostUsage {
    CostUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens
            .checked_add(completion_tokens)
            .expect("the test counts fit"),
        prompt_details: None,
        completion_details: None,
        cache_read_tokens: None,
        numeric_extras: BTreeMap::new(),
    }
}

// the usage, prompt extras and catalog one priced call reads
struct PriceInputs {
    usage: CostUsage,
    extras: PromptExtras,
    catalog: Arc<ModelCatalog>,
}

fn price_inputs(prompt_tokens: i64, completion_tokens: i64) -> PriceInputs {
    PriceInputs {
        usage: cost_usage(prompt_tokens, completion_tokens),
        extras: PromptExtras::default(),
        catalog: BundledCatalog::default().get(),
    }
}

fn token_request<'request>(
    provider: &'request str,
    model: &'request str,
    inputs: &'request PriceInputs,
    service_tier: Option<&'request str>,
) -> TokenPriceRequest<'request> {
    TokenPriceRequest {
        provider,
        model,
        usage: &inputs.usage,
        prompt_extras: &inputs.extras,
        service_tier,
        vertex_location: None,
        catalog: &inputs.catalog,
    }
}

fn charges(result: Result<GenericCostResult, PolicyError>) -> (String, String) {
    let cost = result.expect("the call prices");
    (
        cost.prompt_cost.normalize().to_string(),
        cost.completion_cost.normalize().to_string(),
    )
}

fn unavailable<T>(result: Result<T, PolicyError>) -> String
where
    T: Debug,
{
    match result.expect_err("the call has no price") {
        PolicyError::UnavailableAdapter(provider) => provider,
        PolicyError::InvalidPrice(_) => "invalid price".to_owned(),
        PolicyError::Overflow => "overflow".to_owned(),
    }
}

fn route(model: &str, call_type: CallType) -> VertexRoute {
    let pricing = ProviderPricing;
    pricing
        .vertex_route(model, call_type, &BundledCatalog::default().get())
        .expect("the model has a cost map record")
}

#[test]
fn a_vertex_gemini_call_prices_its_token_rates_from_the_cost_map() {
    let inputs = price_inputs(1000, 500);
    let request = token_request("vertex_ai", "gemini-2.0-flash", &inputs, None);
    let (prompt, completion) = charges(ProviderPricing.token_cost(&request));
    assert_eq!(prompt, "0.00015");
    assert_eq!(completion, "0.0003");
}

#[test]
fn a_vertex_ai_beta_call_reads_the_vertex_record() {
    let inputs = price_inputs(1000, 500);
    let request = token_request("vertex_ai_beta", "gemini-2.0-flash", &inputs, None);
    let (prompt, completion) = charges(ProviderPricing.token_cost(&request));
    assert_eq!(prompt, "0.00015");
    assert_eq!(completion, "0.0003");
}

#[test]
fn a_vertex_regional_location_applies_the_endpoint_uplift() {
    let inputs = price_inputs(1000, 500);
    let request = TokenPriceRequest {
        provider: "vertex_ai",
        model: "claude-haiku-4-5",
        usage: &inputs.usage,
        prompt_extras: &inputs.extras,
        service_tier: None,
        vertex_location: Some("us-east5"),
        catalog: &inputs.catalog,
    };
    let (prompt, completion) = charges(ProviderPricing.token_cost(&request));
    assert_eq!(prompt, "0.0011");
    assert_eq!(completion, "0.00275");
}

#[test]
fn a_character_priced_vertex_model_bills_its_character_rate() {
    let inputs = price_inputs(0, 500);
    let request = CharacterPriceRequest {
        provider: "vertex_ai",
        model: "chirp",
        prompt_characters: Some(1000),
        completion_characters: Some(2000),
        usage: &inputs.usage,
        prompt_extras: &inputs.extras,
        service_tier: None,
        vertex_location: None,
        catalog: &inputs.catalog,
    };
    let (prompt, completion) = charges(ProviderPricing.character_cost(&request));
    assert_eq!(prompt, "0.03");
    assert_eq!(completion, "0");
}

// vertex_ai_beta prices from the vertex_ai record; chirp has no bare cost map key
#[test]
fn a_vertex_ai_beta_character_call_reads_the_vertex_record() {
    let inputs = price_inputs(0, 500);
    let request = CharacterPriceRequest {
        provider: "vertex_ai_beta",
        model: "chirp",
        prompt_characters: Some(1000),
        completion_characters: Some(2000),
        usage: &inputs.usage,
        prompt_extras: &inputs.extras,
        service_tier: None,
        vertex_location: None,
        catalog: &inputs.catalog,
    };
    let (prompt, completion) = charges(ProviderPricing.character_cost(&request));
    assert_eq!(prompt, "0.03");
    assert_eq!(completion, "0");
}

#[test]
fn a_gemini_studio_call_prices_through_the_studio_delegate() {
    let inputs = price_inputs(1000, 500);
    let request = token_request("gemini", "gemini/gemini-2.5-flash", &inputs, None);
    let (prompt, completion) = charges(ProviderPricing.token_cost(&request));
    assert_eq!(prompt, "0.0003");
    assert_eq!(completion, "0.00125");
    let priority = token_request(
        "gemini",
        "gemini/gemini-2.5-flash",
        &inputs,
        Some("priority"),
    );
    let (tiered_prompt, tiered_completion) = charges(ProviderPricing.token_cost(&priority));
    assert_eq!(tiered_prompt, "0.00054");
    assert_eq!(tiered_completion, "0.00225");
}

// get_model_info strips the stable -NNN suffix before it reads the vertex cost map
#[test]
fn a_vertex_gemini_snapshot_name_prices_its_stripped_record() {
    let inputs = price_inputs(1000, 500);
    let request = token_request("vertex_ai", "gemini-2.0-flash-001", &inputs, None);
    let (prompt, completion) = charges(ProviderPricing.token_cost(&request));
    assert_eq!(prompt, "0.00015");
    assert_eq!(completion, "0.0003");
}

// get_model_info rewrites a vertex_ai mistral name to its @latest cost map key
#[test]
fn a_vertex_mistral_name_prices_its_latest_record() {
    let inputs = price_inputs(1000, 500);
    let request = token_request("vertex_ai", "mistral-large", &inputs, None);
    let (prompt, completion) = charges(ProviderPricing.token_cost(&request));
    assert_eq!(prompt, "0.002");
    assert_eq!(completion, "0.003");
}

// get_model_info adds the meta/ namespace a vertex_ai llama name carries in the cost map
#[test]
fn a_vertex_llama_name_prices_its_meta_record() {
    let inputs = price_inputs(1000, 500);
    let request = token_request("vertex_ai", "llama-3.3-70b-instruct-maas", &inputs, None);
    let (prompt, completion) = charges(ProviderPricing.token_cost(&request));
    assert_eq!(prompt, "0.00072");
    assert_eq!(completion, "0.00036");
}

// the Studio formula resolves a dated snapshot through its stripped gemini record
#[test]
fn a_studio_snapshot_name_prices_its_stripped_record() {
    let inputs = price_inputs(1000, 500);
    let request = token_request("gemini", "gemini/gemini-2.5-flash-001", &inputs, None);
    let (prompt, completion) = charges(ProviderPricing.token_cost(&request));
    assert_eq!(prompt, "0.0003");
    assert_eq!(completion, "0.00125");
}

#[test]
fn a_non_google_call_stays_unavailable_for_both_formulas() {
    let inputs = price_inputs(10, 5);
    let token = token_request("anthropic", "claude-3-5-sonnet", &inputs, None);
    assert_eq!(unavailable(ProviderPricing.token_cost(&token)), "anthropic");
    let character = CharacterPriceRequest {
        provider: "anthropic",
        model: "claude-3-5-sonnet",
        prompt_characters: Some(1),
        completion_characters: Some(2),
        usage: &inputs.usage,
        prompt_extras: &inputs.extras,
        service_tier: None,
        vertex_location: None,
        catalog: &inputs.catalog,
    };
    assert_eq!(
        unavailable(ProviderPricing.character_cost(&character)),
        "anthropic"
    );
    // openai/gpt-4o has a token record, so only the vertex gate keeps the character formula off it
    let priced_elsewhere = CharacterPriceRequest {
        provider: "openai",
        model: "gpt-4o",
        prompt_characters: Some(1),
        completion_characters: Some(2),
        usage: &inputs.usage,
        prompt_extras: &inputs.extras,
        service_tier: None,
        vertex_location: None,
        catalog: &inputs.catalog,
    };
    assert_eq!(
        unavailable(ProviderPricing.character_cost(&priced_elsewhere)),
        "openai"
    );
}

#[test]
fn vertex_models_route_between_character_and_token_pricing() {
    assert_eq!(
        route("gemini-2.0-flash", CallType::Completion),
        VertexRoute::Token
    );
    assert_eq!(
        route("claude-haiku-4-5", CallType::Completion),
        VertexRoute::Token
    );
    assert_eq!(route("chirp", CallType::Completion), VertexRoute::Character);
    assert_eq!(route("chirp", CallType::Embedding), VertexRoute::Token);
    assert_eq!(route("chirp", CallType::Aembedding), VertexRoute::Token);
}

#[test]
fn a_vertex_model_outside_the_cost_map_stays_unavailable() {
    let pricing = ProviderPricing;
    assert_eq!(
        unavailable(pricing.vertex_route(
            "gemini",
            CallType::Completion,
            &BundledCatalog::default().get()
        )),
        "vertex_ai"
    );
    let inputs = price_inputs(10, 5);
    let token = token_request("vertex_ai", "not-a-model", &inputs, None);
    assert_eq!(unavailable(pricing.token_cost(&token)), "vertex_ai");
    let character = CharacterPriceRequest {
        provider: "vertex_ai",
        model: "not-a-model",
        prompt_characters: Some(1),
        completion_characters: None,
        usage: &inputs.usage,
        prompt_extras: &inputs.extras,
        service_tier: None,
        vertex_location: None,
        catalog: &inputs.catalog,
    };
    assert_eq!(unavailable(pricing.character_cost(&character)), "vertex_ai");
}

#[test]
fn the_call_type_names_are_the_strings_the_google_router_reads() {
    assert_eq!(call_type_name(CallType::Embedding), "embedding");
    assert_eq!(call_type_name(CallType::Aembedding), "aembedding");
    assert_eq!(call_type_name(CallType::Completion), "completion");
}

#[test]
fn the_delegate_lookup_resolves_prefixed_and_bare_cost_map_keys() {
    let catalog = BundledCatalog::default().get();
    let lookup = GoogleLookup { catalog: &catalog };
    assert!(
        lookup
            .effective_model_info("gemini-2.0-flash", Some("vertex_ai"))
            .is_some()
    );
    assert!(
        lookup
            .effective_model_info("gemini-2.0-flash", Some("vertex_ai_beta"))
            .is_some()
    );
    assert!(
        lookup
            .effective_model_info("gemini/gemini-2.5-flash", Some("gemini"))
            .is_some()
    );
    assert!(
        lookup
            .effective_model_info("gemini", Some("vertex_ai"))
            .is_none()
    );
    // a bare record priced for another provider is not a vertex price
    assert!(
        lookup
            .effective_model_info("gpt-4o", Some("vertex_ai"))
            .is_none()
    );
    assert!(lookup.raw_cost_map_entry("vertex_ai/chirp").is_some());
    assert!(lookup.raw_cost_map_entry("vertex_ai/gemini").is_none());
    let priced = lookup
        .effective_priced_model("chirp", Some("vertex_ai"))
        .expect("the chirp record resolves");
    assert!(priced.record.contains_key("input_cost_per_character"));
}

const ONLY_HERE: &str = r#"{"vertex_ai/gemini-2.0-lane-only": {"input_cost_per_token": 1e-06, "litellm_provider": "vertex_ai", "mode": "chat", "output_cost_per_token": 2e-06}}"#;

#[test]
fn vertex_pricing_reads_the_request_catalog() {
    let only = ModelCatalog::parse(ONLY_HERE.as_bytes(), UnknownFields::Warn).unwrap();
    let pricing = ProviderPricing;
    let model = "gemini-2.0-lane-only";
    let routed = pricing.vertex_route(model, CallType::Completion, &only);
    assert_eq!(routed.unwrap(), VertexRoute::Token);
    let inputs = price_inputs(1000, 500);
    let priced = TokenPriceRequest {
        catalog: &only,
        ..token_request("vertex_ai", model, &inputs, None)
    };
    let (prompt, completion) = charges(pricing.token_cost(&priced));
    assert_eq!(prompt, "0.001");
    assert_eq!(completion, "0.001");
    let missing = token_request("vertex_ai", model, &inputs, None);
    assert_eq!(unavailable(pricing.token_cost(&missing)), "vertex_ai");
    let bundled = pricing.vertex_route(model, CallType::Completion, &inputs.catalog);
    assert_eq!(unavailable(bundled), "vertex_ai");
}
