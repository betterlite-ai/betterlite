use axum::http::HeaderMap;
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::slot_build::snapshot;
use super::{chat_usage, dec, hf_response, hidden_fields};
use crate::app::inference::chat_stream::tests::{WITH_USAGE, billed_stream, booted, config};
use crate::cost_service::NeverCounts;
use crate::cost_service::calculation::ServiceCost;
use crate::cost_service::deployment::{CostInputs, cost_request, regional_charge};

const MODEL: &str = "vertex_ai/gemini-3.5-flash";
const GLOBAL: &str = r#"{"vertex_ai/gemini-3.5-flash":{
    "litellm_provider":"vertex_ai","mode":"chat","supported_regions":["global"],
    "regional_endpoint_uplift_multiplier":1.1,"input_cost_per_token":1,"output_cost_per_token":0
}}"#;

fn vertex_config(options: &str) -> String {
    config("example.com", options)
        .replace("http:", "https:")
        .replace("openai/gpt-4o-mini", MODEL)
}

#[tokio::test]
async fn region_and_rates_stay_together_when_the_catalog_swaps() {
    let (_app, state) = booted(&vertex_config("")).await;
    let store = &state.shared.model_cost;
    store.store(snapshot(GLOBAL));
    let service = state.cost_service.service.as_ref().unwrap();
    let deployment = state.executor.deployments.first().unwrap();
    let usage = chat_usage();
    let hidden = hidden_fields(r#"{"custom_llm_provider":"vertex_ai"}"#);
    let response = hf_response(&usage, Some(&hidden), "gemini-3.5-flash");
    let empty = JsonObject::new();
    let inputs = CostInputs::new(JsonObject::new(), Json::Null, response);
    let vertex = &state.config.sections.vertex_credential_sources;
    let prepare = || {
        let bill = cost_request(deployment, &hidden, &inputs, &empty, CallType::Acompletion);
        let ports = ServiceCost {
            service,
            counter: &NeverCounts,
        };
        regional_charge(ports, service.charge_view(), bill, &empty, vertex)
    };
    let pending = prepare();
    let regional = GLOBAL
        .replace("global", "us-east5")
        .replace("token\":1", "token\":2");
    store.store(snapshot(&regional));
    assert_eq!(pending.await.unwrap().amount, dec("10"));
    assert_eq!(prepare().await.unwrap().amount, dec("22"));
}

#[tokio::test]
async fn vertex_deployment_rate_survives_public_price_changes() {
    let options = format!("      input_cost_per_token: 7\n    model_info:\n      id: {MODEL}\n");
    let (_app, state) = booted(&vertex_config(&options)).await;
    let deployment = state.executor.deployments.first().unwrap();
    assert_eq!(deployment.model_id, MODEL);
    let updated = GLOBAL.replace("token\":1", "token\":2");
    for map in [GLOBAL, &updated] {
        state.shared.model_cost.store(snapshot(map));
        let usage = billed_stream(&state, 0, &HeaderMap::new(), WITH_USAGE).await;
        assert_eq!(usage.cost, Some(dec("14")));
    }
}

#[tokio::test]
async fn vertex_overlay_keeps_configured_off_peak_rates() {
    let extra = format!(
        "    model_info:\n      id: {MODEL}\n      off_peak_pricing:\n        hours_utc: '00:00-00:00'\n        input_cost_per_token: 0.125\n"
    );
    let (_app, state) = booted(&vertex_config(&extra)).await;
    state.shared.model_cost.store(snapshot(GLOBAL));
    let usage = billed_stream(&state, 0, &HeaderMap::new(), WITH_USAGE).await;
    assert_eq!(usage.cost, Some(dec("0.25")));
}

#[tokio::test]
async fn deployment_residency_uses_the_reloaded_regional_multiplier() {
    let yaml = config("eu.api.openai.com", "").replace("http:", "https:");
    let (_app, state) = booted(&yaml).await;
    for (multiplier, expected) in [("1.1", "8.8"), ("1.5", "12")] {
        let map = format!(
            r#"{{"gpt-4o-mini":{{"litellm_provider":"openai","mode":"chat",
                "input_cost_per_token":1,"output_cost_per_token":2,
                "regional_processing_uplift_multiplier_eu":{multiplier}}}}}"#
        );
        state.shared.model_cost.store(snapshot(&map));
        let usage = billed_stream(&state, 0, &HeaderMap::new(), WITH_USAGE).await;
        assert_eq!(usage.cost, Some(dec(expected)));
    }
}
