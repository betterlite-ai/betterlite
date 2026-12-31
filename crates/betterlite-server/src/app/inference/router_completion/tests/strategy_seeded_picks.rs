use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_router::latency_observations::event::{Channel, RequestChannels, SuccessEvent};
use betterlite_router::least_busy::identity::request_count_key;
use rust_decimal::Decimal;

use super::startup::loaded_state;
use super::{ANSWER_JSON, chat_request, environment, install_router};
use crate::app::inference::router_completion::router_completion;
use crate::routing::io_token_limits::Runtime;
use crate::state::ServerState;

fn fixture_answer() -> Serving {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        ANSWER_JSON,
    );
    serve(answer, Duration::ZERO).unwrap()
}

// dep-first sits first in the pool, which is the deployment a cold least-busy pick answers
fn two_deployments(strategy: &str, suffix: &str, first: &Serving, second: &Serving) -> String {
    format!(
        "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-first-{suffix}\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{}/v1\n      api_key: deployment-key\n  - model_name: chat\n    model_info:\n      id: dep-second-{suffix}\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{}/v1\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: {strategy}\n  num_retries: 0\n",
        first.address, second.address
    )
}

fn load(source: &str, variables: &BTreeMap<String, String>) -> Config {
    ConfigLoader {
        lookup: variables.clone(),
    }
    .load(source)
    .unwrap()
}

// startup refuses the stateful strategies until B10431, so the server starts under simple-shuffle and routes under the strategy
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

// one chat call through the proxy's RouterCompletion, then which fixture it reached
async fn call_once(state: &Arc<ServerState>, first: Serving, second: Serving) -> (bool, bool) {
    let completion = router_completion(state).unwrap().completion;
    completion
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    let first_called = !matches!(first.finish(), Err(FixtureError::NoRequest));
    let second_called = !matches!(second.finish(), Err(FixtureError::NoRequest));
    (first_called, second_called)
}

#[tokio::test]
async fn strategy_seeded_least_busy_sends_the_call_to_the_idle_deployment() {
    let (first, second) = (fixture_answer(), fixture_answer());
    let source = two_deployments("least-busy", "busy", &first, &second);
    let state = seeded_state(&source, "least-busy");
    let strategies = &state.token_limits.as_ref().unwrap().strategies;
    let counts = strategies.least_busy.as_ref().unwrap();
    let key = request_count_key("chat", "dep-first-busy").unwrap();
    assert!(counts.add_local(&key, 5).is_none());
    assert_eq!(call_once(&state, first, second).await, (false, true));
}

#[tokio::test]
async fn strategy_seeded_least_busy_without_counts_answers_the_first_deployment() {
    let (first, second) = (fixture_answer(), fixture_answer());
    let source = two_deployments("least-busy", "idle", &first, &second);
    let state = seeded_state(&source, "least-busy");
    assert_eq!(call_once(&state, first, second).await, (true, false));
}

#[tokio::test]
async fn strategy_seeded_latency_sends_the_call_to_the_fastest_deployment() {
    let (first, second) = (fixture_answer(), fixture_answer());
    let source = two_deployments("latency-based-routing", "fast", &first, &second);
    let state = seeded_state(&source, "latency-based-routing");
    let strategies = &state.token_limits.as_ref().unwrap().strategies;
    let samples = strategies.latency.as_ref().unwrap();
    samples
        .record_success(&chat_success("dep-first-fast", 5_i64))
        .unwrap();
    samples
        .record_success(&chat_success("dep-second-fast", 1_i64))
        .unwrap();
    assert_eq!(call_once(&state, first, second).await, (false, true));
}
