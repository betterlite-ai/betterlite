#![cfg(test)]

use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_core::cost::call_price::policy::{
    CharacterPriceRequest, ProviderPricePolicy as _, RerankPriceRequest, SearchPriceRequest,
    TokenPriceRequest, VectorStorePriceRequest,
};
use betterlite_core::routes::CallType;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::price_lookup::PriceRecord;
use betterlite_models::token_cost::prompt_overlap::PromptExtras;
use betterlite_models::usage_sum::Usage;
use betterlite_openai::api::rerank_contracts::records::RerankBilledUnits;
use chrono::DateTime;
use jiff::tz::TimeZoneDatabase;

use super::ProviderPricing;

fn unavailable(error: PolicyError) -> String {
    match error {
        PolicyError::UnavailableAdapter(provider) => provider,
        PolicyError::InvalidPrice(_) => "invalid price".to_owned(),
        PolicyError::Overflow => "overflow".to_owned(),
    }
}

#[test]
fn an_uninstalled_token_or_character_formula_is_a_typed_unavailable_adapter() {
    let usage = CostUsage::from(&Usage::default());
    let extras = PromptExtras::default();
    let token = TokenPriceRequest {
        catalog: &ModelCatalog::default(),
        moment: DateTime::UNIX_EPOCH,
        database: &TimeZoneDatabase::none(),
        provider: "deepseek",
        model: "chat",
        usage: &usage,
        prompt_extras: &extras,
        service_tier: None,
        vertex_location: None,
    };
    let character = CharacterPriceRequest {
        catalog: &ModelCatalog::default(),
        moment: DateTime::UNIX_EPOCH,
        database: &TimeZoneDatabase::none(),
        provider: "vertex_ai",
        model: "gemini",
        prompt_characters: Some(1),
        completion_characters: Some(2),
        usage: &usage,
        prompt_extras: &extras,
        service_tier: None,
        vertex_location: None,
    };
    let pricing = ProviderPricing;
    assert_eq!(
        unavailable(pricing.token_cost(&token).unwrap_err()),
        "deepseek"
    );
    assert_eq!(
        unavailable(pricing.character_cost(&character).unwrap_err()),
        "vertex_ai"
    );
}

#[test]
fn uninstalled_search_and_vector_formulas_are_typed_unavailable_adapters() {
    let search = SearchPriceRequest {
        provider: "tavily",
        model: "search",
        number_of_queries: 1,
        hidden_params: None,
    };
    let response =
        serde_json::from_str(r#"{"object": "o", "search_query": "q", "data": []}"#).unwrap();
    let vector = VectorStorePriceRequest {
        provider: "openai",
        api_type: None,
        response: &response,
    };
    let pricing = ProviderPricing;
    assert_eq!(
        unavailable(pricing.search_cost(&search).unwrap_err()),
        "tavily"
    );
    assert_eq!(
        unavailable(pricing.vector_store_cost(&vector).unwrap_err()),
        "openai"
    );
}

#[test]
fn installed_rerank_pricing_is_free_without_units_and_bills_query_units() {
    let pricing = ProviderPricing;
    let rerank = RerankPriceRequest {
        provider: "cohere",
        model: "rerank-v3",
        billed_units: None,
        model_info: None,
    };
    let rerank_cost = pricing.rerank_cost(&rerank).unwrap();
    assert_eq!(rerank_cost.prompt_cost, rust_decimal::Decimal::ZERO);
    assert_eq!(rerank_cost.completion_cost, rust_decimal::Decimal::ZERO);

    let rerank_units: RerankBilledUnits = serde_json::from_str(r#"{"search_units":2}"#).unwrap();
    let rerank_info: PriceRecord =
        serde_json::from_str(r#"{"input_cost_per_query":0.002}"#).unwrap();
    let priced_rerank = RerankPriceRequest {
        provider: "cohere",
        model: "rerank-v3",
        billed_units: Some(&rerank_units),
        model_info: Some(&rerank_info),
    };
    assert_eq!(
        pricing
            .rerank_cost(&priced_rerank)
            .expect("installed rerank pricing is available")
            .prompt_cost,
        rust_decimal::Decimal::new(4, 3)
    );
}

#[test]
fn an_uninstalled_vertex_route_and_lyria_formula_name_their_provider() {
    let pricing = ProviderPricing;
    assert_eq!(
        unavailable(
            pricing
                .vertex_route("gemini", CallType::Completion, &ModelCatalog::default())
                .unwrap_err()
        ),
        "vertex_ai"
    );
    assert_eq!(
        unavailable(pricing.lyria_cost("vertex_ai_beta", "lyria").unwrap_err()),
        "vertex_ai_beta"
    );
}
