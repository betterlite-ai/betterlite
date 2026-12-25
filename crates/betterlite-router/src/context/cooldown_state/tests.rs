#![cfg(test)]

use std::future::ready;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use tokio::task::yield_now;

use crate::cooldown_state::filter::HealthInputs;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_core::candidates::CandidateSet;
use crate::router_core::route::RouteKind;
use crate::router_core::services::{CoolingDeploymentsFuture, HealthInputsFuture, RouteServices};
use crate::router_core::tests::support::{
    NoLimits, NoServices, Providers, route_context, route_request,
};
use crate::static_eligibility::request::RequestFacts;

use super::apply;

struct CoolingServices {
    cooling: Vec<String>,
    health: HealthInputs,
}

impl RouteServices for CoolingServices {
    fn cooling_deployments<'read>(
        &'read self,
        model_ids: &'read [String],
    ) -> CoolingDeploymentsFuture<'read> {
        let cooling: Vec<String> = self
            .cooling
            .iter()
            .filter(|id| model_ids.contains(id))
            .cloned()
            .collect();
        Box::pin(ready(cooling))
    }

    // the inputs answer after one yield, so the stage only filters on what it awaited
    fn health_inputs(&self) -> HealthInputsFuture<'_> {
        Box::pin(async move {
            yield_now().await;
            self.health.clone()
        })
    }
}

fn health_routing(has_allowed_fails_policy: bool, ids: &[&str]) -> HealthInputs {
    HealthInputs {
        enabled: true,
        has_allowed_fails_policy,
        scoped_groups: None,
        unhealthy: ids.iter().map(|id| (*id).to_owned()).collect(),
    }
}

fn unhealthy(ids: &[&str]) -> HealthInputs {
    health_routing(false, ids)
}

fn deployment(model_name: &str, id: &str) -> DeploymentSpec {
    let mut litellm = JsonObject::new();
    litellm.insert("model".to_owned(), Json::Text(format!("openai/{id}")));
    let mut model_info = JsonObject::new();
    model_info.insert("id".to_owned(), Json::Text(id.to_owned()));
    DeploymentSpec::new(
        model_name.to_owned(),
        litellm,
        model_info,
        JsonObject::new(),
        String::new,
    )
    .unwrap()
}

fn kept(result: &CandidateSet) -> Vec<String> {
    result
        .deployments
        .iter()
        .filter_map(DeploymentSpec::id)
        .map(str::to_owned)
        .collect()
}

async fn apply_pool(cooling: Vec<String>, health: HealthInputs, kind: RouteKind) -> CandidateSet {
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let services = CoolingServices { cooling, health };
    let (limits, params) = (NoLimits, Providers::Unknown);
    let mut route = route_context(&request, &services, &limits, &params);
    route.policy.kind = kind;
    let set = CandidateSet {
        deployments: vec![deployment("gpt-4o", "a"), deployment("gpt-4o", "b")],
    };
    apply(set, &route).await.unwrap()
}

#[tokio::test]
async fn no_cooling_deployment_keeps_the_pool() {
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let (services, limits, params) = (NoServices, NoLimits, Providers::Unknown);
    let route = route_context(&request, &services, &limits, &params);
    let set = CandidateSet {
        deployments: vec![deployment("gpt-4o", "a"), deployment("gpt-4o", "b")],
    };
    let result = apply(set.clone(), &route).await.unwrap();
    assert_eq!(result, set);
}

#[tokio::test]
async fn a_cooling_deployment_leaves_the_pool() {
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let services = CoolingServices {
        cooling: vec![String::from("a")],
        health: HealthInputs::NONE,
    };
    let (limits, params) = (NoLimits, Providers::Unknown);
    let route = route_context(&request, &services, &limits, &params);
    let set = CandidateSet {
        deployments: vec![deployment("gpt-4o", "a"), deployment("gpt-4o", "b")],
    };
    let result = apply(set, &route).await.unwrap();
    assert_eq!(kept(&result), vec![String::from("b")]);
}

#[tokio::test]
async fn an_unhealthy_deployment_leaves_the_pool() {
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let services = CoolingServices {
        cooling: Vec::new(),
        health: unhealthy(&["a"]),
    };
    let (limits, params) = (NoLimits, Providers::Unknown);
    let route = route_context(&request, &services, &limits, &params);
    let set = CandidateSet {
        deployments: vec![deployment("gpt-4o", "a"), deployment("gpt-4o", "b")],
    };
    let result = apply(set, &route).await.unwrap();
    assert_eq!(kept(&result), vec![String::from("b")]);
}

#[tokio::test]
async fn the_health_filter_runs_before_the_cooldown_filter() {
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let services = CoolingServices {
        cooling: vec![String::from("b")],
        health: unhealthy(&["a"]),
    };
    let (limits, params) = (NoLimits, Providers::Unknown);
    let route = route_context(&request, &services, &limits, &params);
    let set = CandidateSet {
        deployments: vec![deployment("gpt-4o", "a"), deployment("gpt-4o", "b")],
    };
    let result = apply(set, &route).await.unwrap();
    assert!(result.deployments.is_empty());
}

#[tokio::test]
async fn an_allowed_fails_policy_keeps_unhealthy_deployments() {
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let mut inputs = unhealthy(&["a"]);
    inputs.has_allowed_fails_policy = true;
    let services = CoolingServices {
        cooling: Vec::new(),
        health: inputs,
    };
    let (limits, params) = (NoLimits, Providers::Unknown);
    let route = route_context(&request, &services, &limits, &params);
    let set = CandidateSet {
        deployments: vec![deployment("gpt-4o", "a"), deployment("gpt-4o", "b")],
    };
    let result = apply(set.clone(), &route).await.unwrap();
    assert_eq!(result, set);
}

#[tokio::test]
async fn all_cooling_with_health_routing_and_policy_keeps_the_pre_cooldown_pool() {
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let services = CoolingServices {
        cooling: vec![String::from("a"), String::from("b")],
        health: health_routing(true, &[]),
    };
    let (limits, params) = (NoLimits, Providers::Unknown);
    let route = route_context(&request, &services, &limits, &params);
    let set = CandidateSet {
        deployments: vec![deployment("gpt-4o", "a"), deployment("gpt-4o", "b")],
    };
    let result = apply(set.clone(), &route).await.unwrap();
    assert_eq!(result, set);
}

#[tokio::test]
async fn all_cooling_without_a_policy_empties_the_pool() {
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let services = CoolingServices {
        cooling: vec![String::from("a"), String::from("b")],
        health: health_routing(false, &[]),
    };
    let (limits, params) = (NoLimits, Providers::Unknown);
    let route = route_context(&request, &services, &limits, &params);
    let set = CandidateSet {
        deployments: vec![deployment("gpt-4o", "a"), deployment("gpt-4o", "b")],
    };
    let result = apply(set, &route).await.unwrap();
    assert!(result.deployments.is_empty());
}

#[tokio::test]
async fn all_cooling_with_health_routing_off_empties_the_pool_even_with_a_policy() {
    let mut health = health_routing(true, &[]);
    health.enabled = false;
    let cooling = vec![String::from("a"), String::from("b")];
    let result = apply_pool(cooling, health, RouteKind::Selection).await;
    assert!(result.deployments.is_empty());
}

#[tokio::test]
async fn partial_cooling_with_health_routing_and_a_policy_keeps_the_other_deployment() {
    let cooling = vec![String::from("a")];
    let result = apply_pool(cooling, health_routing(true, &[]), RouteKind::Selection).await;
    assert_eq!(kept(&result), vec![String::from("b")]);
}

#[tokio::test]
async fn every_candidate_unhealthy_keeps_the_pool() {
    let result = apply_pool(Vec::new(), unhealthy(&["a", "b"]), RouteKind::Selection).await;
    assert_eq!(kept(&result), vec![String::from("a"), String::from("b")]);
}

#[tokio::test]
async fn every_candidate_unhealthy_empties_the_pool_for_a_health_probe() {
    let result = apply_pool(Vec::new(), unhealthy(&["a", "b"]), RouteKind::HealthProbe).await;
    assert!(result.deployments.is_empty());
}
