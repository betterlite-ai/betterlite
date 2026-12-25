#![cfg(test)]

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_logging::latency_alerts::api_base::ApiBaseResolver as _;
use betterlite_models::api_base_lookup::{ApiBaseHooks as _, LoginFreeProvider};
use betterlite_models::decisions::Json;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_sdk::router_completion::ports::ApiBaseLookup as _;
use betterlite_vertex::model_urls::base_url::VertexApiBaseHooks;
use indexmap::IndexMap;
use rstest::rstest;

use super::RuntimeApiBase;
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;

mod deployments;

fn deployment_base(config: &Config, id: &str) -> Option<String> {
    let router = ProxyRouter::build(RouterParts::from_config(
        config,
        false,
        RouterConstruction::default(),
    ))
    .unwrap();
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let queries = router.catalog_queries(&snapshot, &indexes);
    let deployment = queries.lookup.get_deployment(id).unwrap()?;
    let model = litellm_model(deployment);
    RuntimeApiBase::bundled().api_base(model, &deployment.litellm_params)
}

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

#[rstest]
#[case::without_stream(false, "rawPredict")]
#[case::with_stream(true, "streamRawPredict")]
fn shared_hooks_build_vertex_urls(#[case] stream: bool, #[case] action: &str) {
    assert_eq!(
        VertexApiBaseHooks.login_free_api_base(LoginFreeProvider::GithubCopilot),
        None
    );
    assert_eq!(
        VertexApiBaseHooks
            .vertex_claude_url("us-east5", "project-1", "claude-3", stream)
            .unwrap(),
        format!(
            "https://us-east5-aiplatform.googleapis.com/v1/projects/project-1/locations/us-east5/publishers/anthropic/models/claude-3:{action}"
        )
    );
}
