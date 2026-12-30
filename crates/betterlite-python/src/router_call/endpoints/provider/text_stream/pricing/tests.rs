#![cfg(test)]

use super::{Clock, Pricing, RequestMap, TextSession};
use betterlite_core::cost::context::ProviderInference as _;
use betterlite_models::decisions::Json;
use betterlite_models::price_lookup::PriceLookup as _;
use betterlite_streaming::stream_chunk_shaping::records::JsonObject;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::cost::{CostInput, StreamLogging as _};
use chrono::DateTime;
use jiff::tz::db;
use rust_decimal::Decimal;
use std::time::Duration;

fn fixed_pricing(options: &str, elapsed: Duration) -> Pricing {
    let clock = Clock {
        elapsed: Box::new(move || elapsed),
        moment: || DateTime::UNIX_EPOCH,
        zones: db(),
    };
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let mut args: RequestMap = serde_json::from_str(options).unwrap();
    args.insert(
        "model".to_owned(),
        Json::Text("openai/gpt-3.5-turbo-instruct".to_owned()),
    );
    Pricing::take(&mut args, &session, clock).unwrap().unwrap()
}

#[test]
fn requested_model_fallback() {
    let pricing = fixed_pricing(
        r#"{"base_model":"missing-base","_router_text_pricing":{}}"#,
        Duration::ZERO,
    );
    let usage: Usage =
        serde_json::from_str(r#"{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}"#)
            .unwrap();
    let mut input = CostInput {
        model: "missing-reply",
        usage: &usage,
        hidden_params: &JsonObject::new(),
    };
    assert_eq!(pricing.provider(), Some("text-completion-openai"));
    let inferred = pricing.inferred_provider(input.model).unwrap();
    assert_eq!(inferred.slug(), "text-completion-openai");
    let raw = pricing.raw_cost_map_entry("davinci-002").unwrap();
    assert!(raw.contains_key("input_cost_per_token"));
    assert!(
        pricing
            .effective_model_info("missing-base", pricing.provider())
            .is_none()
    );
    let requested = pricing.response_cost(&input).unwrap();
    assert_eq!(requested, Some("0.0000225".parse().unwrap()));
    input.model = "davinci-002";
    let assembled = pricing.response_cost(&input).unwrap();
    assert_eq!(assembled, Some("0.000024".parse().unwrap()));
}

#[test]
fn duration_only_pricing() {
    let pricing = fixed_pricing(
        r#"{"input_cost_per_second":0.2,"model_info":{"id":"east"},"_router_text_pricing":{"input_cost_per_second":0.2}}"#,
        Duration::from_millis(1_250),
    );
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
    check_schedule(
        r#"{"model_info":{"id":"east"},"_router_text_pricing":{"off_peak_pricing":{"hours_utc":"00:00-01:00","input_cost_per_token":0.001}}}"#,
        "0.003018",
        "0.0000225",
    );
    check_schedule(
        r#"{"input_cost_per_token":0.1,"model_info":{"id":"east"},"_router_text_pricing":{"input_cost_per_token":0.1,"output_cost_per_token":0.2,"off_peak_pricing":{"hours_utc":"00:00-01:00","input_cost_per_token":0.01,"output_cost_per_token":0.02}}}"#,
        "0.21",
        "2.1",
    );
}

fn check_schedule(args: &str, peak_discount: &str, normal: &str) {
    let mut pricing = fixed_pricing(args, Duration::ZERO);
    let provider = pricing.provider();
    assert!(pricing.effective_priced_model("east", provider).is_some());
    assert!(
        pricing
            .effective_priced_model("missing", provider)
            .is_none()
    );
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
        Some(peak_discount.parse().unwrap())
    );
    pricing.clock.moment = || DateTime::from_timestamp(3600, 0).unwrap();
    assert_eq!(
        pricing.response_cost(&input).unwrap(),
        Some(normal.parse().unwrap())
    );
}

#[test]
fn custom_requested_model_fallback() {
    let usage: Usage =
        serde_json::from_str(r#"{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}"#)
            .unwrap();
    let input = CostInput {
        model: "davinci-002",
        usage: &usage,
        hidden_params: &JsonObject::new(),
    };
    let without_id = fixed_pricing(
        r#"{"input_cost_per_token":0.1,"_router_text_pricing":{"input_cost_per_token":0.1}}"#,
        Duration::ZERO,
    );
    let without_rates = fixed_pricing(
        r#"{"input_cost_per_token":0.1,"model_info":{"id":"east"},"_router_text_pricing":{"mode":"completion"}}"#,
        Duration::ZERO,
    );
    let cache_only = fixed_pricing(
        r#"{"cache_read_input_token_cost":0.1,"model_info":{"id":"east"},"_router_text_pricing":{"cache_read_input_token_cost":0.1}}"#,
        Duration::ZERO,
    );
    let requested = Some("0.0000225".parse().unwrap());
    assert_eq!(cache_only.response_cost(&input).unwrap(), requested);
    assert_eq!(without_id.response_cost(&input).unwrap(), requested);
    assert_eq!(without_rates.response_cost(&input).unwrap(), requested);
    let prefixed = fixed_pricing(
        r#"{"base_model":"openai/davinci-002","_router_text_pricing":{}}"#,
        Duration::ZERO,
    );
    let unknown = CostInput {
        model: "missing",
        ..input
    };
    assert_eq!(
        prefixed.response_cost(&unknown).unwrap(),
        Some("0.000024".parse().unwrap())
    );
}
