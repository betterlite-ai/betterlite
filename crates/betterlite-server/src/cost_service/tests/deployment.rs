use std::sync::Arc;

use axum::http::HeaderMap;
use betterlite_core::cost::recording::{CostCalculation as _, VertexRegionNormalizer as _};
use betterlite_core::routes::CallType;
use betterlite_logging::fields::usage::{Usage, parse::usage_from_mapping};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_vertex::endpoint_target::cost_region::CatalogRegions;
use rstest::rstest;
use rust_decimal::Decimal;

use super::slot_build::snapshot;
use super::{chat_usage, dec, hf_response, hidden_fields};
use crate::app::inference::chat_stream::tests::{WITH_USAGE, billed_stream, booted, config};
use crate::cost_service::calculation::{RecordedCost, ServiceCost};
use crate::cost_service::deployment::{CostInputs, calculate, cost_request, regional_charge};
use crate::cost_service::{NeverCounts, view::ChargeView};
use crate::state::ServerState;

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

async fn cost_after_swap(state: &Arc<ServerState>, map: &str) -> Decimal {
    state.shared.model_cost.store(snapshot(map));
    let usage = billed_stream(state, 0, &HeaderMap::new(), WITH_USAGE).await;
    usage.cost.expect("the stream reports its charge")
}

async fn vertex_charge(state: &ServerState, usage: &Usage) -> Decimal {
    let hidden = hidden_fields(r#"{"custom_llm_provider":"vertex_ai"}"#);
    let response = hf_response(usage, Some(&hidden), "gemini-3.5-flash");
    let inputs = CostInputs::new(JsonObject::new(), Json::Null, response);
    let empty = JsonObject::new();
    let deployment = state.executor.deployments.first().unwrap();
    let bill = cost_request(deployment, &hidden, &inputs, &empty, CallType::Acompletion);
    calculate(state, 0, bill).await.unwrap().amount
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
        regional_charge(ports, ChargeView::load(service), bill, &empty, vertex)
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
    assert_eq!(cost_after_swap(&state, GLOBAL).await, dec("14"));
    let updated = GLOBAL.replace("token\":1", "token\":2");
    assert_eq!(cost_after_swap(&state, &updated).await, dec("14"));
}

#[tokio::test]
async fn deployment_alias_cannot_redirect_a_canonical_vertex_region() {
    let extra =
        "      input_cost_per_token: 7\n    model_info:\n      id: vertex_ai/gemini-3.5-pro\n";
    let (_app, state) = booted(&vertex_config(extra)).await;
    let catalog = r#"{
        "vertex_ai/gemini-3.5-flash": {
            "litellm_provider":"vertex_ai","mode":"chat","supported_regions":["global"],
            "input_cost_per_token":1,"output_cost_per_token":0
        },
        "vertex_ai/gemini-3.5-pro": {
            "litellm_provider":"vertex_ai","mode":"chat","supported_regions":["us-east5"],
            "aliases":["vertex_ai/gemini-3.5-flash"],"regional_endpoint_uplift_multiplier":1.5,
            "input_cost_per_token":2,"output_cost_per_token":0
        }
    }"#;
    state.shared.model_cost.store(snapshot(catalog));
    // The deployment charges the pro rate but the request still targets the global flash endpoint.
    assert_eq!(vertex_charge(&state, &chat_usage()).await, dec("70"));
}

#[rstest]
#[case::null_falls_back("null", "0.000004")]
#[case::explicit_zero("0", "0.0000032")]
#[tokio::test]
async fn deployment_tier_cache_rate_distinguishes_null_from_zero(
    #[case] cache_rate: &str,
    #[case] expected: &str,
) {
    let extra = format!(
        "      tiered_pricing:\n        - range: [0, 10]\n          input_cost_per_token: '4e-07'\n          cache_read_input_token_cost: {cache_rate}\n    model_info:\n      id: {MODEL}\n"
    );
    let (_app, state) = booted(&vertex_config(&extra)).await;
    state.shared.model_cost.store(snapshot(GLOBAL));
    let fields = hidden_fields(
        r#"{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15,
        "prompt_tokens_details":{"cached_tokens":2}}"#,
    );
    let usage = usage_from_mapping(&fields).unwrap();
    assert_eq!(vertex_charge(&state, &usage).await, dec(expected));
}

#[tokio::test]
async fn vertex_overlay_keeps_configured_off_peak_rates() {
    let extra = format!(
        "    model_info:\n      id: {MODEL}\n      off_peak_pricing:\n        hours_utc: '00:00-00:00'\n        input_cost_per_token: 0.125\n"
    );
    let (_app, state) = booted(&vertex_config(&extra)).await;
    assert_eq!(cost_after_swap(&state, GLOBAL).await, dec("0.25"));
}

#[tokio::test]
async fn deployment_residency_uses_the_reloaded_regional_multiplier() {
    let yaml = config("eu.api.openai.com", "").replace("http:", "https:");
    let (_app, state) = booted(&yaml).await;
    let initial = r#"{"gpt-4o-mini":{"litellm_provider":"openai","mode":"chat",
        "input_cost_per_token":1,"output_cost_per_token":2,
        "regional_processing_uplift_multiplier_eu":1.1}}"#;
    assert_eq!(cost_after_swap(&state, initial).await, dec("8.8"));
    let updated = initial.replace("1.1", "1.5");
    assert_eq!(cost_after_swap(&state, &updated).await, dec("12"));
}

#[rstest]
#[case::scientific("4e-07", "0.0000008")]
#[case::exact_decimal("0.1234567890123456789", "0.2469135780246913578")]
#[tokio::test]
async fn vertex_deployment_accepts_quoted_tier_rates(#[case] rate: &str, #[case] expected: &str) {
    let extra = format!(
        "      tiered_pricing:\n        - range: [0, 10]\n          input_cost_per_token: '{rate}'\n    model_info:\n      id: {MODEL}\n"
    );
    let (_app, state) = booted(&vertex_config(&extra)).await;
    assert_eq!(cost_after_swap(&state, GLOBAL).await, dec(expected));
}

#[rstest]
#[case::no_hours("[{}]", "2")]
#[case::valid_sibling("[{}, {hours_utc: '00:00-00:00'}]", "0.25")]
#[tokio::test]
async fn vertex_deployment_skips_windows_without_hours(
    #[case] windows: &str,
    #[case] expected: &str,
) {
    let extra = format!(
        "    model_info:\n      id: {MODEL}\n      off_peak_pricing:\n        windows: {windows}\n        input_cost_per_token: 0.125\n"
    );
    let (_app, state) = booted(&vertex_config(&extra)).await;
    assert_eq!(cost_after_swap(&state, GLOBAL).await, dec(expected));
}

#[tokio::test]
async fn private_registration_does_not_count_against_the_public_catalog_limit() {
    let extra = "      input_cost_per_token: 7\n      output_cost_per_token: 0\n    model_info: {id: private}\n";
    let (_app, state) = booted(&config("127.0.0.1:1", extra)).await;
    let entries: JsonObject = (0..10_000_usize)
        .map(|number| (format!("model-{number}"), Json::Object(JsonObject::new())))
        .collect();
    let map = serde_json::to_string(&entries).unwrap();
    assert_eq!(cost_after_swap(&state, &map).await, dec("14"));
    let loaded = state.shared.model_cost.load();
    assert_eq!(loaded.catalog.entries.len(), 10_000);
    assert!(!loaded.cost_map.entries.contains_key("private"));
}

#[tokio::test]
async fn stream_recorder_keeps_the_view_that_selected_its_vertex_region() {
    let (_app, state) = booted(&vertex_config("")).await;
    let store = &state.shared.model_cost;
    store.store(snapshot(GLOBAL));
    let ports = ServiceCost {
        service: state.cost_service.service.as_ref().unwrap(),
        counter: &NeverCounts,
    };
    let stream = RecordedCost {
        ports: &ports,
        view: Arc::new(ChargeView::load(ports.service)),
    };
    let regions = CatalogRegions {
        catalog: &stream.view.lookup.snapshot.catalog,
    };
    let region = regions.region(MODEL, None);
    assert_eq!(region, "global");
    let usage = chat_usage();
    let hidden = hidden_fields(r#"{"custom_llm_provider":"vertex_ai"}"#);
    let response = hf_response(&usage, Some(&hidden), "gemini-3.5-flash");
    let inputs = CostInputs::new(JsonObject::new(), Json::Null, response);
    let empty = JsonObject::new();
    let deployment = state.executor.deployments.first().unwrap();
    let mut bill = cost_request(deployment, &hidden, &inputs, &empty, CallType::Acompletion);
    bill.vertex_location = Some(&region);
    assert_eq!(ports.calculate(&bill).await.unwrap().amount, dec("10"));
    let regional = GLOBAL
        .replace("global", "us-east5")
        .replace("token\":1", "token\":2");
    store.store(snapshot(&regional));
    assert_eq!(stream.calculate(&bill).await.unwrap().amount, dec("10"));
    // The router supplies a preferred location. Its own charge selects the new region and rate together.
    assert_eq!(ports.calculate(&bill).await.unwrap().amount, dec("22"));
    bill.custom_llm_provider = None;
    assert_eq!(ports.calculate(&bill).await.unwrap().amount, dec("22"));
}
