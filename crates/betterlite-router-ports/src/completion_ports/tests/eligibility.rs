use std::collections::BTreeSet;
use std::future::ready;
use std::sync::Arc;

use betterlite_router::complexity_placement_gates::eligibility::{
    EligibilityError, EligibilityProbe, GroupEligibility as _,
};
use betterlite_router::cooldown_state::filter::HealthInputs;
use betterlite_router::router_core::services::{HealthInputsFuture, RouteServices};
use betterlite_sdk::router_completion::ports::Routing as _;
use betterlite_sdk::router_completion::types::Selection;

use super::support::{Cooldowns, Cooling, Services, chat_request, routing_config, two_deployments};
use crate::completion_ports::routing::RoutingAdapter;

const EXHAUSTED: &str = "No deployments available for selected model";

// health routing has marked both deployments of the chat group unhealthy
struct Unhealthy;

impl RouteServices for Unhealthy {
    fn health_inputs(&self) -> HealthInputsFuture<'_> {
        Box::pin(ready(HealthInputs {
            enabled: true,
            has_allowed_fails_policy: false,
            scoped_groups: None,
            unhealthy: BTreeSet::from([String::from("dep-a"), String::from("dep-b")]),
        }))
    }
}

fn adapter(services: Arc<dyn RouteServices>) -> RoutingAdapter {
    let mut config = routing_config(Vec::new(), Arc::new(Cooldowns::default()));
    config.services = services;
    RoutingAdapter {
        source: Arc::new(two_deployments()),
        config: Arc::new(config),
    }
}

async fn can_serve(routing: &RoutingAdapter, group: &str) -> Result<bool, EligibilityError> {
    let mut request = chat_request(group);
    let probe = EligibilityProbe {
        model_group: group,
        messages: None,
        input: None,
        request_kwargs: &mut request,
        health_check_probe: true,
    };
    routing.can_serve(probe).await
}

fn exhausted(result: &Result<bool, EligibilityError>) -> bool {
    matches!(result, Err(EligibilityError::ValueError { message, .. }) if message.starts_with(EXHAUSTED))
}

#[tokio::test]
async fn a_group_with_a_live_deployment_can_serve() {
    let routing = adapter(Arc::new(Services));
    assert!(can_serve(&routing, "chat").await.unwrap());
}

#[tokio::test]
async fn an_unknown_group_is_the_bad_request_the_route_raises() {
    let routing = adapter(Arc::new(Services));
    let result = can_serve(&routing, "missing").await;
    assert!(
        matches!(result, Err(EligibilityError::BadRequest { model_group }) if model_group == "missing")
    );
}

#[tokio::test]
async fn every_deployment_cooling_down_exhausts_the_group() {
    let routing = adapter(Arc::new(Cooling(Vec::new())));
    assert!(exhausted(&can_serve(&routing, "chat").await));
}

// the route keeps an all-unhealthy pool as a last resort, while the probe flag says no deployment can serve
#[tokio::test]
async fn an_all_unhealthy_group_fails_the_probe_but_still_routes() {
    let routing = adapter(Arc::new(Unhealthy));
    assert!(exhausted(&can_serve(&routing, "chat").await));
    let request = chat_request("chat");
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let picked = routing.select(&selection).await.unwrap();
    assert_eq!(picked.model_name, "chat");
}
