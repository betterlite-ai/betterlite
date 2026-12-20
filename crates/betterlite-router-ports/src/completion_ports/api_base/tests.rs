#![cfg(test)]

use betterlite_logging::latency_alerts::api_base::ApiBaseResolver as _;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::RuntimeApiBase;
use betterlite_sdk::router_completion::ports::ApiBaseLookup as _;

#[test]
fn custom_base_wins() {
    let mut params = IndexMap::new();
    params.insert(
        "api_base".to_owned(),
        Json::Text("http://custom.test/base".to_owned()),
    );
    assert_eq!(
        RuntimeApiBase::bundled().resolve("gpt-4o", &params),
        Ok(Some("http://custom.test/base".to_owned()))
    );
}

#[test]
fn no_login_has_no_base() {
    assert_eq!(
        RuntimeApiBase::bundled().resolve("github_copilot/gpt-4", &IndexMap::new()),
        Ok(None)
    );
}

#[test]
fn vertex_claude_url() {
    let mut params = IndexMap::new();
    params.insert(
        "vertex_location".to_owned(),
        Json::Text("us-central1".to_owned()),
    );
    params.insert("vertex_project".to_owned(), Json::Text("proj".to_owned()));
    assert_eq!(
        RuntimeApiBase::bundled().resolve("vertex_ai/claude-3-5-sonnet@20240620", &params),
        Ok(Some("https://us-central1-aiplatform.googleapis.com/v1/projects/proj/locations/us-central1/publishers/anthropic/models/claude-3-5-sonnet@20240620:rawPredict".to_owned()))
    );
}

#[test]
fn uses_deployment_base() {
    let mut params = IndexMap::new();
    params.insert(
        String::from("api_base"),
        Json::Text(String::from("https://proxy.test")),
    );
    let resolver = RuntimeApiBase::bundled();
    assert_eq!(
        resolver.api_base("openai/gpt-4o", &params).as_deref(),
        Some("https://proxy.test")
    );
}

#[test]
fn openai_default() {
    let resolver = RuntimeApiBase::bundled();
    assert_eq!(
        resolver
            .api_base("openai/gpt-4o", &IndexMap::new())
            .as_deref(),
        Some("https://api.openai.com")
    );
}

#[test]
fn bad_location_has_no_base() {
    let resolver = RuntimeApiBase::bundled();
    let mut params = IndexMap::new();
    params.insert(
        String::from("vertex_location"),
        Json::Text(String::from("bad/location")),
    );
    params.insert(
        String::from("vertex_project"),
        Json::Text(String::from("proj")),
    );
    let model = "vertex_ai/claude-3-5-sonnet@20240620";
    resolver.resolve(model, &params).unwrap_err();
    assert_eq!(resolver.api_base(model, &params), None);
}
