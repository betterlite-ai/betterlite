#![cfg(test)]

use std::sync::Arc;

use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_prompts::arguments::json::Json;

use super::{body, chat, deployment, deployment_with_catalog};

fn moonshot_reasoning_catalog() -> Arc<ModelCatalog> {
    let source = r#"{"moonshot/kimi-r":{"litellm_provider":"moonshot","mode":"chat","supports_reasoning":true}}"#;
    Arc::new(ModelCatalog::parse(source.as_bytes(), UnknownFields::Reject).unwrap())
}

#[test]
fn sail_maps_reasoning_effort_its_parent_list_does_not() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"sail-model","api_base":"https://sail.test/v1","api_key":"sail-key"}"#,
    );
    let prepared = chat(
        "sail",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"reasoning_effort":"high"}"#,
        false,
    );
    assert_eq!(
        body(&prepared).get("reasoning_effort"),
        Some(&Json::Text(String::from("high")))
    );
}

#[test]
fn sail_settings_drop_params_drops_an_unknown_tier() {
    let selected = deployment(
        "litellm_settings:\n  drop_params: true\n",
        &[],
        r#"{"model":"sail-model","api_base":"https://sail.test/v1","api_key":"sail-key"}"#,
    );
    let prepared = chat(
        "sail",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"service_tier":"bogus"}"#,
        false,
    );
    assert!(body(&prepared).get("service_tier").is_none());
}

#[test]
fn nadir_maps_the_parameters_its_own_list_allows() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"nadir-model","api_base":"https://mock.test/v1","api_key":"nadir-key"}"#,
    );
    let prepared = chat(
        "nadir",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"temperature":0.5,"response_format":{"type":"json_object"}}"#,
        false,
    );
    let prepared_body = body(&prepared);
    assert_eq!(
        prepared_body.get("temperature"),
        Some(&serde_json::from_str::<Json>("0.5").unwrap())
    );
    assert!(prepared_body.get("response_format").is_some());
}

#[test]
fn nadir_uses_only_its_explicit_key() {
    let selected = deployment(
        "litellm_settings:\n  api_key: global-key\n",
        &[],
        r#"{"model":"nadir-model","api_base":"https://mock.test/v1"}"#,
    );
    let prepared = chat(
        "nadir",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert!(prepared.http.headers.get("authorization").is_none());
}

#[test]
fn ovhcloud_chat_maps_the_parent_parameter_list() {
    let selected = deployment(
        "litellm_settings:\n  ovhcloud_key: fixture-ovhcloud\n",
        &[("OVHCLOUD_API_BASE", "https://ovh.test/v1")],
        r#"{"model":"ovh-model"}"#,
    );
    let prepared = chat(
        "ovhcloud",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"temperature":0.5}"#,
        false,
    );
    assert_eq!(
        body(&prepared).get("temperature"),
        Some(&serde_json::from_str::<Json>("0.5").unwrap())
    );
}

#[test]
fn moonshot_drops_temperature_for_a_reasoning_model() {
    let selected = deployment_with_catalog(
        "",
        &[],
        r#"{"model":"kimi-r","api_base":"https://moonshot.test/v1","api_key":"moonshot-key"}"#,
        moonshot_reasoning_catalog(),
    );
    let prepared = chat(
        "moonshot",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"temperature":0.5}"#,
        false,
    );
    assert!(body(&prepared).get("temperature").is_none());
}

#[test]
fn llama_removes_non_schema_response_formats() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"llama","api_base":"https://llama.test/v1","api_key":"llama-key"}"#,
    );
    let prepared = chat(
        "meta_llama",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"response_format":{"type":"json_object"}}"#,
        false,
    );
    assert!(!body(&prepared).contains_key("response_format"));
}
