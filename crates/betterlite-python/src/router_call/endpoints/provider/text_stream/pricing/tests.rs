#![cfg(test)]

use super::{Plan, Pricing};
use betterlite_models::source::CatalogStore;
use betterlite_streaming::stream_chunk_shaping::records::JsonObject;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::cost::{CostInput, StreamLogging as _};
use rust_decimal::Decimal;
use std::time::Duration;

#[test]
fn requested_model_fallback() {
    let store = CatalogStore::bundled();
    let plan: Plan = serde_json::from_str(r#"{"base_model":"missing-base"}"#).unwrap();
    let pricing = Pricing::new(&store, "gpt-3.5-turbo-instruct", plan);
    let usage: Usage =
        serde_json::from_str(r#"{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}"#)
            .unwrap();
    for (model, expected) in [("missing-reply", "0.0000225"), ("davinci-002", "0.000024")] {
        let input = CostInput {
            model,
            usage: &usage,
            hidden_params: &JsonObject::new(),
        };
        let cost = pricing.response_cost(&input).unwrap();
        assert_eq!(cost, Some(expected.parse().unwrap()));
    }
}

#[test]
fn duration_only_pricing() {
    let store = CatalogStore::bundled();
    let plan: Plan = serde_json::from_str(
        r#"{"custom_pricing":true,"router_model_id":"east","prices":{"input_cost_per_second":0.2}}"#,
    )
    .unwrap();
    let pricing = Pricing::new(&store, "gpt-3.5-turbo-instruct", plan);
    let input = CostInput {
        model: "davinci-002",
        usage: &Usage::default(),
        hidden_params: &JsonObject::new(),
    };
    assert_eq!(pricing.cost(&input, Duration::ZERO), Some(Decimal::ZERO));
    let cost = pricing.cost(&input, Duration::from_millis(1_250));
    assert_eq!(cost, Some("0.25".parse().unwrap()));
}
