#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router::latency_observations::event::{Channel, RequestChannels, SuccessEvent};
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router_ports::completion_ports::routing::RoutingAdapter;
use betterlite_sdk::router_completion::ports::Routing as _;
use betterlite_sdk::router_completion::types::{Deployment, Selection};
use rust_decimal::Decimal;

use crate::app::inference::router_completion::tests::{
    chat_request, install_router, routing_adapter, state_from,
};
use crate::state::ServerState;

// simple-shuffle never picks the weight 0 deployment, so only a latency selection reaches dep-two
const CONFIG: &str = "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      weight: 1\n  - model_name: chat\n    model_info:\n      id: dep-two\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      weight: 0\nrouter_settings:\n  routing_strategy: simple-shuffle\n";

fn apply(state: &Arc<ServerState>, strategy: &str) {
    let values = BTreeMap::from([(
        String::from("routing_strategy"),
        JsonValue::String(strategy.to_owned()),
    )]);
    let applied = AppliedSettings::from_values(&values).unwrap();
    let router = state.shared.router.get().unwrap();
    *router
        .applied
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Arc::new(applied);
}

fn id_of(deployment: &Deployment) -> String {
    let Some(Json::Text(id)) = deployment.model_info.get("id") else {
        panic!("the picked deployment carries no id");
    };
    id.clone()
}

async fn picked(adapter: &RoutingAdapter) -> String {
    let request = chat_request();
    let selection = Selection("chat", &Json::Null, None, &request, None, None);
    id_of(&adapter.select(&selection).await.unwrap())
}

// the synchronous path reads the services through SyncRouteServices
async fn picked_sync(adapter: &RoutingAdapter) -> String {
    let request = chat_request();
    let selection = Selection("chat", &Json::Null, None, &request, None, None);
    id_of(&adapter.select_sync(&selection).await.unwrap())
}

fn seed(adapter: &RoutingAdapter, deployment_id: &str, seconds: i64) {
    let latency = adapter.config.services.latency().unwrap();
    let event = SuccessEvent {
        call_type: None,
        channels: RequestChannels {
            litellm_metadata: Channel::Present(Some("chat")),
            metadata: Channel::Absent,
        },
        deployment_id: Some(deployment_id),
        stream: false,
        start_time: Decimal::ZERO,
        end_time: Decimal::from(seconds),
        completion_start_time: None,
        usage: None,
    };
    latency.record_success(&event).unwrap();
}

#[tokio::test]
async fn strategy_switch_builds_the_latency_service_once_and_picks_the_faster_deployment() {
    let state = state_from(CONFIG, &BTreeMap::new());
    assert!(install_router(&state, false));
    let adapter = routing_adapter(&state);
    assert_eq!(picked(&adapter).await, "dep-one");
    assert!(adapter.config.services.latency().is_none());
    apply(&state, "latency-based-routing");
    picked(&adapter).await;
    let built = adapter.config.services.latency().unwrap();
    seed(&adapter, "dep-one", 10_i64);
    seed(&adapter, "dep-two", 1_i64);
    assert_eq!(picked(&adapter).await, "dep-two");
    assert_eq!(picked_sync(&adapter).await, "dep-two");
    let read = adapter.config.services.latency().unwrap();
    assert!(Arc::ptr_eq(&built, &read));
}

#[tokio::test]
async fn strategy_switch_keeps_the_latency_service_after_its_strategy_retires() {
    let state = state_from(CONFIG, &BTreeMap::new());
    assert!(install_router(&state, false));
    let adapter = routing_adapter(&state);
    apply(&state, "latency-based-routing");
    picked(&adapter).await;
    let built = adapter.config.services.latency().unwrap();
    apply(&state, "simple-shuffle");
    assert_eq!(picked(&adapter).await, "dep-one");
    apply(&state, "latency-based-routing");
    picked(&adapter).await;
    let rebuilt = adapter.config.services.latency().unwrap();
    assert!(Arc::ptr_eq(&built, &rebuilt));
}
