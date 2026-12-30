#![cfg(test)]

use std::sync::Arc;

use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_models::catalog::CatalogError;
use betterlite_models::decisions::Json;
use betterlite_tokenizer::count::runtime::runtime_counter;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use super::SlotCosts;
use crate::cost_service::CostServiceError;
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::passthrough_runtime::cost::B068Costs;
use crate::routes::tests::{empty_config, state_for};
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;
use crate::state::cost_service::{CostInputs, SlotError, build_cost_service};
use betterlite_core::cost::completion::lookup::LookupError;

const GPT_4O_REPLY: &str = r#"{"id":"chat-1","object":"chat.completion","model":"gpt-4o","usage":{"prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500}}"#;

fn counter_for(state: &ServerState) -> Arc<dyn BillingTokenCounter> {
    let client = Arc::new(state.shared.client.clone());
    let counter = runtime_counter(
        &state.config,
        &client,
        &state.shared.model_cost.load().catalog,
    )
    .unwrap();
    Arc::new(TokenizerCounter {
        counter: Arc::new(counter),
    })
}

fn chat_request(body: &Json) -> ResponseCostRequest<'_> {
    ResponseCostRequest {
        response: body,
        model: "gpt-4o",
        custom_llm_provider: Some("openai"),
        custom_pricing: Some(false),
        router_model_id: None,
    }
}

#[test]
fn slot_costs_price_a_chat_reply_as_b068_costs_do() {
    let state = state_for(&empty_config());
    let counter = counter_for(&state);
    let inputs = CostInputs {
        environment: &state.shared.environment,
        model_cost: &state.shared.model_cost,
        http: &state.shared.http,
        overrides: &state.shared.config_sync.runtime_overrides,
    };
    let service = build_cost_service(&state.config, inputs, TimeZoneDatabase::from_env()).unwrap();
    let b068 = B068Costs {
        service: Arc::new(service),
        counter: Arc::clone(&counter),
    };
    let slot = SlotCosts {
        server: Arc::clone(&state),
        counter,
    };
    let body: Json = serde_json::from_str(GPT_4O_REPLY).unwrap();
    let request = chat_request(&body);
    let slot_cost = ResponseCostService::completion_cost(&slot, &request).unwrap();
    let b068_cost = ResponseCostService::completion_cost(&b068, &request).unwrap();
    assert!(slot_cost > Decimal::ZERO, "charged: {slot_cost}");
    assert_eq!(slot_cost, b068_cost);
}

#[test]
fn slot_costs_answer_a_failure_naming_the_slot_error() {
    let shared = state_for(&empty_config());
    let mut owned = Arc::into_inner(shared).unwrap();
    owned.cost_service.service = Err(SlotError::Service(CostServiceError::Lookup(
        LookupError::Catalog(CatalogError::TooLarge {
            size: 2_usize,
            limit: 1_usize,
        }),
    )));
    let state = Arc::new(owned);
    let slot = SlotCosts {
        counter: counter_for(&state),
        server: state,
    };
    let body: Json = serde_json::from_str(GPT_4O_REPLY).unwrap();
    let failure = ResponseCostService::completion_cost(&slot, &chat_request(&body)).unwrap_err();
    let message = failure.to_string();
    assert!(
        message.contains("model catalog is 2 bytes, over the 1 byte limit"),
        "{message}"
    );
}
