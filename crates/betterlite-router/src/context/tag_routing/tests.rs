#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object;

use crate::context::{RouteStage, run};
use crate::deployment_catalog::error::CatalogLookupError;
use crate::router_core::candidates::CandidateSet;
use crate::router_core::error::RoutingError;
use crate::router_core::tests::support::{
    NoLimits, NoServices, Providers, deployment, route_context, route_request,
};
use crate::static_eligibility::request::RequestFacts;

use super::apply;

fn tagged(tags: &[&str]) -> Json {
    Json::List(
        tags.iter()
            .map(|tag| Json::Text((*tag).to_owned()))
            .collect(),
    )
}

fn candidates() -> CandidateSet {
    CandidateSet {
        deployments: vec![
            deployment("gpt-4o", "a", &[("tags", tagged(&["alpha"]))]),
            deployment("gpt-4o", "b", &[("tags", tagged(&["beta"]))]),
        ],
    }
}

fn kwargs(text: &str) -> Object {
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn without_request_kwargs_the_pool_passes_through() {
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let (services, limits, params) = (NoServices, NoLimits, Providers::Unknown);
    let route = route_context(&request, &services, &limits, &params);
    let set = candidates();
    let routed = apply(set.clone(), &route).await.unwrap();
    assert_eq!(routed, set);
}

#[tokio::test]
async fn request_tags_keep_the_matching_deployment() {
    let object = kwargs(r#"{"enable_tag_filtering": true, "metadata": {"tags": ["alpha"]}}"#);
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let (services, limits, params) = (NoServices, NoLimits, Providers::Unknown);
    let mut route = route_context(&request, &services, &limits, &params);
    route.policy.prompt.request_kwargs = Some(&object);
    let routed = run(RouteStage::TagRouting, candidates(), &route)
        .await
        .unwrap();
    assert_eq!(routed.deployments.len(), 1);
    assert_eq!(
        routed
            .deployments
            .first()
            .and_then(|deployment| deployment.id()),
        Some("a")
    );
}

#[tokio::test]
async fn a_group_model_info_override_enables_filtering() {
    let object = kwargs(r#"{"metadata": {"tags": ["beta"]}}"#);
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let (services, limits, params) = (NoServices, NoLimits, Providers::Unknown);
    let mut route = route_context(&request, &services, &limits, &params);
    route.policy.prompt.request_kwargs = Some(&object);
    let mut set = candidates();
    set.deployments[1]
        .model_info
        .insert("enable_tag_filtering".to_owned(), Json::Bool(true));
    let routed = apply(set, &route).await.unwrap();
    assert_eq!(routed.deployments.len(), 1);
    assert_eq!(
        routed
            .deployments
            .first()
            .and_then(|deployment| deployment.id()),
        Some("b")
    );
}

#[tokio::test]
async fn a_tag_with_no_healthy_answer_reports_the_tag_error() {
    let object = kwargs(r#"{"enable_tag_filtering": true, "metadata": {"tags": ["gamma"]}}"#);
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let (services, limits, params) = (NoServices, NoLimits, Providers::Unknown);
    let mut route = route_context(&request, &services, &limits, &params);
    route.policy.prompt.request_kwargs = Some(&object);
    let error = apply(candidates(), &route).await.unwrap_err();
    let RoutingError::Catalog(CatalogLookupError::Reserved { message }) = error else {
        panic!("the tag error is a catalog reservation");
    };
    assert_eq!(
        message,
        "Not allowed to access model due to tags configuration. Passed model=gpt-4o and tags=['gamma']"
    );
}

#[tokio::test]
async fn an_empty_pool_stays_empty() {
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let (services, limits, params) = (NoServices, NoLimits, Providers::Unknown);
    let route = route_context(&request, &services, &limits, &params);
    let routed = apply(CandidateSet::default(), &route).await.unwrap();
    assert!(routed.deployments.is_empty());
}
