use std::sync::Arc;
use std::time::Duration;

use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::registry::phases::CallbackPhase;

use super::strategy_seeded_picks::{LATENCY_CALLS, answer, called, complete, two_deployments};
use super::{environment, install_router, state_from};
use crate::routing::router_core::strategy_state::loggers::tests::logged;
use crate::routing::router_core::strategy_state::loggers::{
    LATENCY_NAME, LEAST_BUSY_NAME, SelectorLoggers,
};
use crate::state::ServerState;

// the server boots under the strategy, and its selector loggers sit in the registry as fill_registry leaves them
fn logged_state(source: &str) -> Arc<ServerState> {
    let state = state_from(source, &environment());
    assert!(install_router(&state, false));
    let loggers = SelectorLoggers::of_server(&state);
    loggers.register(&mut state.shared.callbacks.write().unwrap());
    state
}

// the success the chat route hands the registry's success loggers for a reply that took the given seconds
async fn log_success(state: &ServerState, class_name: &str, deployment: &str, seconds: i64) {
    let event = logged("acompletion", deployment, seconds);
    let loggers = state
        .shared
        .callbacks
        .read()
        .unwrap()
        .loggers(CallbackPhase::Success);
    let logger = loggers
        .into_iter()
        .find(|logger| logger.callback_name() == class_name)
        .unwrap();
    logger.async_log_success_event(event).await.unwrap();
}

// the first call's pre-call keeps it counted until its success, so the second goes to the idle deployment and the third back
#[tokio::test]
async fn strategy_logged_least_busy_sends_the_next_call_to_the_idle_deployment() {
    let first = serve_each(vec![answer(); 2]).unwrap();
    let second = serve(answer(), Duration::ZERO).unwrap();
    let source = two_deployments("least-busy", "logged", first.address, second.address);
    let state = logged_state(&source);
    complete(&state, 2).await;
    log_success(&state, LEAST_BUSY_NAME, "dep-first-logged", 1_i64).await;
    complete(&state, 1).await;
    assert_eq!(first.finish().unwrap().len(), 2);
    assert!(called(second));
}

// the latencies the registry's LowestLatencyLoggingHandler logged steer every later pick to the faster deployment
#[tokio::test]
async fn strategy_logged_latency_sends_every_call_to_the_fastest_deployment() {
    let slow = serve(answer(), Duration::ZERO).unwrap();
    let fast = serve_each(vec![answer(); LATENCY_CALLS]).unwrap();
    let source = two_deployments("latency-based-routing", "timed", slow.address, fast.address);
    let state = logged_state(&source);
    log_success(&state, LATENCY_NAME, "dep-first-timed", 5_i64).await;
    log_success(&state, LATENCY_NAME, "dep-second-timed", 1_i64).await;
    complete(&state, LATENCY_CALLS).await;
    assert!(!called(slow));
    assert_eq!(fast.finish().unwrap().len(), LATENCY_CALLS);
}
