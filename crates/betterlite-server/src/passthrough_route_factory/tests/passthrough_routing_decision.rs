use std::sync::Arc;

use rstest::rstest;

use super::super::PassThroughEndpoint;
use super::super::ports::{AdapterRoute, RouterFacts};
use super::super::testing::Scripted;
use super::support;

fn endpoint_with(
    scripted: &Arc<Scripted>,
    facts: Option<RouterFacts>,
    user_model: Option<&str>,
) -> PassThroughEndpoint {
    scripted.state().router = facts;
    let mut service = support::service(scripted);
    service.user_model = user_model.map(str::to_owned);
    let (endpoint, _adapter_id) =
        support::adapter_endpoint_with(scripted, service, support::params(support::ADAPTER_TARGET));
    endpoint
}

async fn route_of(
    scripted: &Arc<Scripted>,
    endpoint: &PassThroughEndpoint,
    body: &str,
) -> AdapterRoute {
    let mut request = support::request(body);
    support::call_default(endpoint, &mut request).await.unwrap();
    scripted.state().adapter_called[0].0
}

#[tokio::test]
async fn an_api_key_in_the_data_calls_the_adapter_directly() {
    let scripted = support::scripted();
    let endpoint = endpoint_with(&scripted, None, None);
    let route = route_of(
        &scripted,
        &endpoint,
        r#"{"model": "m", "api_key": "sk-upstream"}"#,
    )
    .await;
    assert_eq!(route, AdapterRoute::Direct);
}

#[tokio::test]
async fn a_recognized_model_is_routed_through_the_router() {
    let scripted = support::scripted();
    let facts = RouterFacts {
        model_names: vec!["m".to_owned()],
        has_default_deployment: false,
        pattern_count: 0,
        deployment_names: Vec::new(),
    };
    let endpoint = endpoint_with(&scripted, Some(facts), None);
    scripted.state().recognized = vec!["m".to_owned()];
    let route = route_of(&scripted, &endpoint, r#"{"model": "m"}"#).await;
    assert_eq!(route, AdapterRoute::Router);
}

#[tokio::test]
async fn a_default_deployment_handles_an_unknown_model() {
    let scripted = support::scripted();
    let endpoint = endpoint_with(&scripted, Some(support::router()), None);
    let route = route_of(&scripted, &endpoint, r#"{"model": "unknown"}"#).await;
    assert_eq!(route, AdapterRoute::Router);
}

#[tokio::test]
async fn a_pattern_handles_an_unknown_model() {
    let scripted = support::scripted();
    let facts = RouterFacts {
        model_names: vec!["other".to_owned()],
        has_default_deployment: false,
        pattern_count: 1,
        deployment_names: Vec::new(),
    };
    let endpoint = endpoint_with(&scripted, Some(facts), None);
    let route = route_of(&scripted, &endpoint, r#"{"model": "m"}"#).await;
    assert_eq!(route, AdapterRoute::Router);
}

#[tokio::test]
async fn a_deployment_name_routes_to_that_deployment() {
    let scripted = support::scripted();
    let facts = RouterFacts {
        model_names: vec!["m".to_owned()],
        has_default_deployment: false,
        pattern_count: 0,
        deployment_names: vec!["m".to_owned()],
    };
    let endpoint = endpoint_with(&scripted, Some(facts), None);
    let route = route_of(&scripted, &endpoint, r#"{"model": "m"}"#).await;
    assert_eq!(route, AdapterRoute::RouterDeployment);
}

#[tokio::test]
async fn a_user_model_falls_back_to_the_direct_adapter() {
    let scripted = support::scripted();
    let endpoint = endpoint_with(&scripted, None, Some("cli-model"));
    let route = route_of(&scripted, &endpoint, r#"{"model": "request-model"}"#).await;
    assert_eq!(route, AdapterRoute::Direct);
    assert_eq!(
        support::first_adapter_data(&scripted)["model"].as_str(),
        Some("cli-model")
    );
}

#[tokio::test]
async fn a_model_in_the_model_names_without_a_default_is_not_routed() {
    let scripted = support::scripted();
    let facts = RouterFacts {
        model_names: vec!["m".to_owned()],
        has_default_deployment: false,
        pattern_count: 0,
        deployment_names: Vec::new(),
    };
    let endpoint = endpoint_with(&scripted, Some(facts), None);
    let mut request = support::request(r#"{"model": "m"}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.code, "400");
}

#[rstest]
#[case::listed_model_with_a_default_deployment(vec!["m".to_owned()], true)]
#[case::unlisted_model_without_a_default_or_pattern(vec!["other".to_owned()], false)]
#[tokio::test]
async fn a_model_the_routing_branches_exclude_is_not_routed(
    #[case] model_names: Vec<String>,
    #[case] has_default_deployment: bool,
) {
    let scripted = support::scripted();
    let facts = RouterFacts {
        model_names,
        has_default_deployment,
        pattern_count: 0,
        deployment_names: Vec::new(),
    };
    let endpoint = endpoint_with(&scripted, Some(facts), None);
    let mut request = support::request(r#"{"model": "m"}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.code, "400");
}

#[tokio::test]
async fn no_route_raises_the_model_not_found_error() {
    let scripted = support::scripted();
    let endpoint = endpoint_with(&scripted, None, None);
    let mut request = support::request(r#"{"model": "missing"}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.code, "400");
    assert_eq!(error.error_type, "invalid_request_error");
    assert_eq!(
        error.message,
        "completion: Invalid model name passed in model=missing. Call `/v1/models` to view available models for your key."
    );
    assert!(scripted.state().adapter_called.is_empty());
}
