#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use secrecy::{ExposeSecret, SecretString};

use super::connect_params;
use crate::app::inference::response_cache::tests::deployment;

fn vertex_deployment() -> ChatDeployment {
    let mut picked = deployment();
    picked.api_key = Some(SecretString::from("sk-deployment"));
    picked.vertex_project = Some("project-a".to_owned());
    picked.vertex_project_alias = Some("vertex_ai_project");
    picked.vertex_location = Some("us-central1".to_owned());
    picked.vertex_location_alias = Some("vertex_location");
    picked.vertex_location_secondary = Some(("vertex_ai_location", "europe-west4".to_owned()));
    picked.vertex_credentials = Some(SecretString::from("/keys/service.json"));
    picked.vertex_credentials_alias = Some("vertex_credentials");
    picked
}

fn data(body: &str) -> JsonMap {
    serde_json::from_str(body).unwrap()
}

fn text(value: &str) -> Option<Json> {
    Some(Json::Text(value.to_owned()))
}

// the picked deployment's litellm_params reach the connect under the names it configured, where the call data has none
#[test]
fn the_deployment_fills_what_the_call_data_leaves_out() {
    let picked = vertex_deployment();
    let params = connect_params(&data(r#"{"model":"realtime-a"}"#), &picked).unwrap();
    assert_eq!(params.api_base.as_deref(), Some("http://upstream.test"));
    assert_eq!(
        params.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-deployment")
    );
    assert_eq!(params.timeout, Some(picked.timeout_seconds));
    assert_eq!(params.vertex_project, None);
    assert_eq!(params.vertex_ai_project.as_deref(), Some("project-a"));
    assert_eq!(params.vertex_location.as_deref(), Some("us-central1"));
    assert_eq!(params.vertex_ai_location.as_deref(), Some("europe-west4"));
    assert_eq!(params.vertex_credentials, text("/keys/service.json"));
    assert_eq!(params.api_version, None);
}

// response_kwargs = {**litellm_params, **kwargs}: every key the pre-call data carries wins over the deployment's
#[test]
fn the_call_data_wins_over_the_deployment() {
    let body = r#"{"api_base":"http://override.test","api_key":"sk-data","api_version":"2025-04-01","timeout":5,"vertex_ai_project":"project-b","vertex_credentials":{"type":"service_account"},"aws_region_name":"us-west-2"}"#;
    let params = connect_params(&data(body), &vertex_deployment()).unwrap();
    assert_eq!(params.api_base.as_deref(), Some("http://override.test"));
    assert_eq!(
        params.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-data")
    );
    assert_eq!(params.api_version.as_deref(), Some("2025-04-01"));
    assert_eq!(params.timeout, Some(5.0_f64));
    assert_eq!(params.vertex_ai_project.as_deref(), Some("project-b"));
    assert_eq!(params.vertex_location.as_deref(), Some("us-central1"));
    assert_eq!(
        params.vertex_credentials,
        Some(serde_json::from_str(r#"{"type":"service_account"}"#).unwrap())
    );
    assert_eq!(params.aws_region_name.as_deref(), Some("us-west-2"));
}
