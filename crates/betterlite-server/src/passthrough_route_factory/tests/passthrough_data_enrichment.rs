use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;

use super::super::ports::CompletionService;
use super::super::testing::Scripted;
use super::support;

async fn call_with_settings(scripted: &Arc<Scripted>, service: CompletionService, body: &str) {
    let (endpoint, _adapter_id) =
        support::adapter_endpoint_with(scripted, service, support::params(support::ADAPTER_TARGET));
    scripted.state().router = Some(support::router());
    let mut request = support::request(body);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_proxy_settings_and_version_reach_adding_litellm_data() {
    let scripted = support::scripted();
    let mut service = support::service(&scripted);
    service.general_settings = support::json_map(r#"{"store_model_in_db": true}"#);
    service.version = Some("1.2.3".to_owned());
    call_with_settings(&scripted, service, r#"{"model": "gpt-4"}"#).await;
    let state = scripted.state();
    assert_eq!(state.enriched_calls.len(), 1);
    assert_eq!(
        state.enriched_calls[0].0,
        support::json_map(r#"{"store_model_in_db": true}"#)
    );
    assert_eq!(state.enriched_calls[0].1.as_deref(), Some("1.2.3"));
    drop(state);
    assert_eq!(
        support::first_adapter_data(&scripted)["scripted_enrichment"],
        JsonValue::Bool(true)
    );
}

#[tokio::test]
async fn the_cli_temperature_overrides_the_request_value() {
    let scripted = support::scripted();
    let mut service = support::service(&scripted);
    service.cli.temperature = Some(0.25_f64);
    call_with_settings(
        &scripted,
        service,
        r#"{"model": "gpt-4", "temperature": 0.9}"#,
    )
    .await;
    assert_eq!(
        support::first_adapter_data(&scripted)["temperature"].as_f64(),
        Some(0.25_f64)
    );
}

#[tokio::test]
async fn the_remaining_cli_overrides_replace_the_request_values() {
    let scripted = support::scripted();
    let mut service = support::service(&scripted);
    service.cli.request_timeout = Some(3.5_f64);
    service.cli.max_tokens = Some(9_i64);
    service.cli.api_base = Some("http://cli.example".to_owned());
    call_with_settings(
        &scripted,
        service,
        r#"{"model": "gpt-4", "request_timeout": 1.0, "max_tokens": 4, "api_base": "http://body.example"}"#,
    )
    .await;
    let data = support::first_adapter_data(&scripted);
    assert_eq!(data["request_timeout"].as_f64(), Some(3.5_f64));
    assert_eq!(data["max_tokens"].as_i64(), Some(9_i64));
    assert_eq!(data["api_base"].as_str(), Some("http://cli.example"));
}

#[tokio::test]
async fn the_request_values_survive_without_cli_overrides() {
    let scripted = support::scripted();
    let service = support::service(&scripted);
    call_with_settings(
        &scripted,
        service,
        r#"{"model": "gpt-4", "temperature": 0.9, "max_tokens": 4, "api_base": "http://body.example"}"#,
    )
    .await;
    let data = support::first_adapter_data(&scripted);
    assert_eq!(data["temperature"].as_f64(), Some(0.9_f64));
    assert_eq!(data["max_tokens"].as_i64(), Some(4_i64));
    assert_eq!(data["api_base"].as_str(), Some("http://body.example"));
    assert!(data.get("request_timeout").is_none());
}
