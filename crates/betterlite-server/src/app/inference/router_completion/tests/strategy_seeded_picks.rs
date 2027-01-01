use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_models::decisions::Json;
use betterlite_router::latency_observations::event::{Channel, RequestChannels, SuccessEvent};
use betterlite_router::least_busy::identity::request_count_key;
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_sdk::router_completion::types::Selection;
use rust_decimal::Decimal;

use super::startup::loaded_state;
use super::{ANSWER_JSON, chat_request, environment, install_router};
use crate::app::inference::router_completion::inputs::Inputs;
use crate::app::inference::router_completion::{proxy_seam, router_completion};
use crate::routing::io_token_limits::Runtime;
use crate::state::ServerState;

// a cold latency pick between two unseen deployments is a coin toss, so a dozen calls in a row prove the samples steer it
pub(super) const LATENCY_CALLS: usize = 12;

// one deployment that allows one request a minute under the v2 strategy, with the model rate limit check left off so only v2 refuses
const V2_LIMITED: &str = "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-limited\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      rpm: 1\nrouter_settings:\n  routing_strategy: usage-based-routing-v2\n  num_retries: 0\n";

pub(crate) fn answer() -> Vec<u8> {
    reply(
        "200 OK",
        &[("content-type", "application/json")],
        ANSWER_JSON,
    )
}

// dep-first sits first in the pool, which is the deployment a cold least-busy pick answers
pub(crate) fn two_deployments(
    strategy: &str,
    suffix: &str,
    first: SocketAddr,
    second: SocketAddr,
) -> String {
    format!(
        "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-first-{suffix}\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{first}/v1\n      api_key: deployment-key\n  - model_name: chat\n    model_info:\n      id: dep-second-{suffix}\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{second}/v1\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: {strategy}\n  num_retries: 0\n"
    )
}

fn load(source: &str, variables: &BTreeMap<String, String>) -> Config {
    ConfigLoader {
        lookup: variables.clone(),
    }
    .load(source)
    .unwrap()
}

// the server starts under simple-shuffle, so no selector logger is registered and only the seeded state steers the pick
fn seeded_state(source: &str, strategy: &str) -> Arc<ServerState> {
    let variables = environment();
    let shuffled = load(&source.replace(strategy, "simple-shuffle"), &variables);
    let mut raw = loaded_state(&shuffled, &variables);
    raw.config = load(source, &variables);
    let runtime = Runtime::new(&raw.config, Arc::clone(&raw.shared.router)).unwrap();
    raw.token_limits = Some(runtime);
    let state = Arc::new(raw);
    assert!(install_router(&state, false));
    state
}

// the given number of chat calls through the proxy's RouterCompletion, one after another
async fn complete(state: &Arc<ServerState>, calls: usize) {
    let completion = router_completion(state).unwrap().completion;
    for _call in 0..calls {
        completion
            .acompletion(chat_request(), None, None)
            .await
            .unwrap();
    }
}

// a chat call on the deployment that took the given seconds from start to end
fn chat_success(id: &str, seconds: i64) -> SuccessEvent<'_> {
    SuccessEvent {
        call_type: None,
        channels: RequestChannels {
            litellm_metadata: Channel::Present(Some("chat")),
            metadata: Channel::Absent,
        },
        deployment_id: Some(id),
        stream: false,
        start_time: Decimal::ZERO,
        end_time: Decimal::from(seconds),
        completion_start_time: None,
        usage: None,
    }
}

pub(super) fn called(serving: Serving) -> bool {
    !matches!(serving.finish(), Err(FixtureError::NoRequest))
}

// the count is seeded through the RoutingState pass-through selection reads, so the completion pick reads that one store
#[tokio::test]
async fn strategy_seeded_least_busy_sends_the_call_to_the_idle_deployment() {
    let first = serve(answer(), Duration::ZERO).unwrap();
    let second = serve(answer(), Duration::ZERO).unwrap();
    let source = two_deployments("least-busy", "busy", first.address, second.address);
    let state = seeded_state(&source, "least-busy");
    let counts = state.routing.services().least_busy().unwrap();
    let key = request_count_key("chat", "dep-first-busy").unwrap();
    assert!(counts.add_local(&key, 5).is_none());
    complete(&state, 1).await;
    assert_eq!((called(first), called(second)), (false, true));
}

#[tokio::test]
async fn strategy_seeded_least_busy_without_counts_answers_the_first_deployment() {
    let first = serve(answer(), Duration::ZERO).unwrap();
    let second = serve(answer(), Duration::ZERO).unwrap();
    let source = two_deployments("least-busy", "idle", first.address, second.address);
    let state = seeded_state(&source, "least-busy");
    complete(&state, 1).await;
    assert_eq!((called(first), called(second)), (true, false));
}

#[tokio::test]
async fn strategy_seeded_latency_sends_every_call_to_the_fastest_deployment() {
    let first = serve(answer(), Duration::ZERO).unwrap();
    let second = serve_each(vec![answer(); LATENCY_CALLS]).unwrap();
    let source = two_deployments(
        "latency-based-routing",
        "fast",
        first.address,
        second.address,
    );
    let state = seeded_state(&source, "latency-based-routing");
    let strategies = &state.token_limits.as_ref().unwrap().strategies;
    let samples = strategies.latency.as_ref().unwrap();
    samples
        .record_success(&chat_success("dep-first-fast", 5_i64))
        .unwrap();
    samples
        .record_success(&chat_success("dep-second-fast", 1_i64))
        .unwrap();
    complete(&state, LATENCY_CALLS).await;
    assert!(!called(first));
    assert_eq!(second.finish().unwrap().len(), LATENCY_CALLS);
}

// the v2 rpm check counts the first check and refuses the second, so the routing port runs it before the call
#[tokio::test]
async fn strategy_seeded_v2_pre_call_refuses_the_deployment_at_its_rpm() {
    let state = seeded_state(V2_LIMITED, "usage-based-routing-v2");
    let completion = router_completion(&state).unwrap().completion;
    let request = chat_request();
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let routing = &completion.parts.routing;
    let picked = routing.select(&selection).await.unwrap();
    assert_eq!(
        picked.model_info.get("id"),
        Some(&Json::Text(String::from("dep-limited")))
    );
    routing.check(&picked, &request).await.unwrap();
    let refused = routing.check(&picked, &request).await.unwrap_err();
    assert!(matches!(refused.class, ErrorClass::RateLimit(_)));
}

// routing_strategy_pre_call_checks runs before the optional checks, so the v2 check leads the routing port's list
#[tokio::test]
async fn strategy_seeded_v2_pre_call_runs_before_the_model_rate_limit_check() {
    let state = seeded_state(V2_LIMITED, "usage-based-routing-v2");
    let seam = proxy_seam(&state).unwrap();
    let inputs = Inputs::load(&state, &seam).unwrap();
    let runtime = state.token_limits.as_ref().unwrap();
    let config = inputs.routing_config(seam.config, runtime).unwrap();
    assert_eq!(config.checks.len(), 2);
    let registered = &runtime.strategies;
    assert!(registered.active_v2().is_some());
    let leading = config.checks.first().unwrap();
    assert!(ptr::addr_eq(Arc::as_ptr(leading), Arc::as_ptr(registered)));
}
