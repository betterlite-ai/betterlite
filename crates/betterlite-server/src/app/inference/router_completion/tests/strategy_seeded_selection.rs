use std::sync::Arc;

use betterlite_config::types::RoutingStrategy;
use betterlite_http_fixture::error::FixtureError;
use betterlite_router::latency_observations::event::{Channel, RequestChannels, SuccessEvent};
use betterlite_router::least_busy::identity::request_count_key;
use rust_decimal::Decimal;

use super::cooldown_selection::fixture_answer;
use super::{chat_request, environment, install_router, server_state};
use crate::app::inference::router_completion::router_completion;
use crate::routing::io_token_limits::Runtime;
use crate::state::ServerState;

fn two_deployments(first_base: &str, second_base: &str) -> String {
    format!(
        "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: {first_base}\n      api_key: deployment-key\n  - model_name: chat\n    model_info:\n      id: dep-two\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {second_base}\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n"
    )
}

// chat_executor accepts only simple-shuffle until B10431, so the state switches to the strategy afterwards and builds its routing Runtime again
fn routed_with(source: &str, strategy: RoutingStrategy) -> Arc<ServerState> {
    let mut raw = server_state(source, &environment());
    raw.config.router_settings.routing_strategy = Some(strategy);
    let router = Arc::clone(&raw.shared.router);
    raw.token_limits = Some(Runtime::new(&raw.config, router, &raw.shared.cache).unwrap());
    let state = Arc::new(raw);
    assert!(install_router(&state, false));
    state
}

// one success the latency callback records for a chat call that took the given seconds
fn record_latency(state: &ServerState, deployment_id: &str, seconds: i64) {
    let strategies = &state.token_limits.as_ref().unwrap().strategies;
    let event = SuccessEvent {
        call_type: None,
        channels: RequestChannels {
            litellm_metadata: Channel::Absent,
            metadata: Channel::Present(Some("chat")),
        },
        deployment_id: Some(deployment_id),
        stream: false,
        start_time: Decimal::ZERO,
        end_time: Decimal::from(seconds),
        completion_start_time: None,
        usage: None,
    };
    let latency = strategies.latency.as_ref().unwrap();
    latency.record_success(&event).unwrap();
}

#[tokio::test]
async fn strategy_seeded_latency_sends_the_call_to_the_faster_deployment() {
    let slow = fixture_answer();
    let fast = fixture_answer();
    let source = two_deployments(
        &format!("http://{}/v1", slow.address),
        &format!("http://{}/v1", fast.address),
    );
    let state = routed_with(&source, RoutingStrategy::LatencyBasedRouting);
    record_latency(&state, "dep-one", 5);
    record_latency(&state, "dep-two", 1);
    let completion = router_completion(&state).unwrap().completion;
    completion
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    fast.finish().unwrap();
    assert!(matches!(slow.finish(), Err(FixtureError::NoRequest)));
}

// with no counts the least-busy pick is the first deployment, so the seeded calls in flight move it to the second
#[tokio::test]
async fn strategy_seeded_least_busy_sends_the_call_to_the_idle_deployment() {
    let busy = fixture_answer();
    let idle = fixture_answer();
    let source = two_deployments(
        &format!("http://{}/v1", busy.address),
        &format!("http://{}/v1", idle.address),
    );
    let state = routed_with(&source, RoutingStrategy::LeastBusy);
    let strategies = &state.token_limits.as_ref().unwrap().strategies;
    let counts = strategies.least_busy.as_ref().unwrap();
    let key = request_count_key("chat", "dep-one").unwrap();
    assert!(counts.add_local(&key, 3).is_none());
    let completion = router_completion(&state).unwrap().completion;
    completion
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    idle.finish().unwrap();
    assert!(matches!(busy.finish(), Err(FixtureError::NoRequest)));
}
