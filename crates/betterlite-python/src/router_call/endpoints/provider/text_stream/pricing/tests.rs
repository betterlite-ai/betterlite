#![cfg(test)]

use super::{Clock, Plan, Pricing};
use betterlite_core::cost::context::ProviderInference as _;
use betterlite_models::source::CatalogStore;
use betterlite_streaming::stream_chunk_shaping::records::JsonObject;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::cost::{CostInput, StreamLogging as _};
use chrono::DateTime;
use jiff::tz::db;
use rust_decimal::Decimal;
use std::time::Duration;

fn fixed_pricing(model: &str, plan: Plan, elapsed: Duration) -> Pricing {
    let clock = Clock {
        elapsed: Box::new(move || elapsed),
        moment: || DateTime::UNIX_EPOCH,
        zones: db(),
    };
    Pricing {
        catalog: CatalogStore::bundled().load(),
        requested: model.to_owned(),
        provider: "openai".to_owned(),
        service_tier: None,
        plan,
        clock,
    }
}

#[test]
fn requested_model_fallback() {
    let plan: Plan = serde_json::from_str(r#"{"base_model":"missing-base"}"#).unwrap();
    let pricing = fixed_pricing("gpt-3.5-turbo-instruct", plan, Duration::ZERO);
    let usage: Usage =
        serde_json::from_str(r#"{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}"#)
            .unwrap();
    let mut input = CostInput {
        model: "missing-reply",
        usage: &usage,
        hidden_params: &JsonObject::new(),
    };
    assert_eq!(pricing.provider(), Some("openai"));
    assert_eq!(
        pricing.inferred_provider(input.model).unwrap().slug(),
        "openai"
    );
    let requested = pricing.response_cost(&input).unwrap();
    assert_eq!(requested, Some("0.0000225".parse().unwrap()));
    input.model = "davinci-002";
    let assembled = pricing.response_cost(&input).unwrap();
    assert_eq!(assembled, Some("0.000024".parse().unwrap()));
}

#[test]
fn duration_only_pricing() {
    let plan: Plan = serde_json::from_str(
        r#"{"custom_pricing":true,"router_model_id":"east","prices":{"input_cost_per_second":0.2}}"#,
    )
    .unwrap();
    let pricing = fixed_pricing("gpt-3.5-turbo-instruct", plan, Duration::from_millis(1_250));
    let input = CostInput {
        model: "davinci-002",
        usage: &Usage::default(),
        hidden_params: &JsonObject::new(),
    };
    assert_eq!(pricing.cost(&input, Duration::ZERO), Some(Decimal::ZERO));
    let cost = pricing.response_cost(&input).unwrap();
    assert_eq!(cost, Some("0.25".parse().unwrap()));
}

#[test]
fn off_peak_requested_model_fallback() {
    let plan: Plan = serde_json::from_str(
        r#"{"custom_pricing":true,"router_model_id":"east","prices":{"input_cost_per_token":0.1,"output_cost_per_token":0.2,"off_peak_pricing":{"hours_utc":"00:00-01:00","input_cost_per_token":0.01,"output_cost_per_token":0.02}}}"#,
    )
    .unwrap();
    let mut pricing = fixed_pricing("gpt-3.5-turbo-instruct", plan, Duration::ZERO);
    let usage: Usage =
        serde_json::from_str(r#"{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}"#)
            .unwrap();
    let input = CostInput {
        model: "davinci-002",
        usage: &usage,
        hidden_params: &JsonObject::new(),
    };
    assert_eq!(
        pricing.response_cost(&input).unwrap(),
        Some("0.21".parse().unwrap())
    );
    pricing.clock.moment = || DateTime::from_timestamp(3600, 0).unwrap();
    assert_eq!(
        pricing.response_cost(&input).unwrap(),
        Some("2.1".parse().unwrap())
    );
    pricing.plan.router_model_id = None;
    assert_eq!(
        pricing.response_cost(&input).unwrap(),
        Some("0.0000225".parse().unwrap())
    );
}
