#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object;

use crate::context::{RouteStage, run};
use crate::router_core::candidates::CandidateSet;
use crate::router_core::error::RoutingError;
use crate::router_core::tests::support::{
    NoLimits, NoServices, Providers, deployment, route_context, route_request,
};
use crate::static_eligibility::request::RequestFacts;
use crate::tag_routing::error::TagRoutingError;
use crate::tag_routing::service::TagPolicy;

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
    let RoutingError::TagRouting(tag_error) = error else {
        panic!("the tag error keeps its type through the stage");
    };
    assert_eq!(
        tag_error,
        TagRoutingError::NoDeployments {
            model: "gpt-4o".to_owned(),
            tags: "['gamma']".to_owned(),
        }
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

// update_settings' enable_tag_filtering reaches the route through the policy, with no request-level flag
#[tokio::test]
async fn the_router_tag_policy_turns_filtering_on() {
    let object = kwargs(r#"{"metadata": {"tags": ["beta"]}}"#);
    let policy = TagPolicy {
        enable_tag_filtering: Some(true),
        match_any: true,
        routing_prefix: String::new(),
    };
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let (services, limits, params) = (NoServices, NoLimits, Providers::Unknown);
    let mut route = route_context(&request, &services, &limits, &params);
    route.policy.prompt.request_kwargs = Some(&object);
    let unfiltered = apply(candidates(), &route).await.unwrap();
    assert_eq!(unfiltered.deployments.len(), 2);
    route.policy.tags = Some(&policy);
    let routed = apply(candidates(), &route).await.unwrap();
    let ids: Vec<&str> = routed
        .deployments
        .iter()
        .filter_map(|deployment| deployment.id())
        .collect();
    assert_eq!(ids, ["b"]);
}
