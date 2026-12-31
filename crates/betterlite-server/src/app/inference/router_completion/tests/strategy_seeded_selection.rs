use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve_each};
use betterlite_models::decisions::Json;
use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::latency_observations::event::{Channel, RequestChannels, SuccessEvent};
use betterlite_router::least_busy::identity::AttemptFacts;
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::Selection;
use rstest::rstest;
use rust_decimal::Decimal;

use super::{
    ANSWER_JSON, BASE_CONFIG, chat_request, environment, hidden_model_id, install_router,
    json_request, model_of, response_body, router_completion, startup,
};
use crate::state::ServerState;

// Only executor startup still rejects stateful strategies. Give the router the actual loaded settings.
pub(crate) fn configured(source: &str, variables: &BTreeMap<String, String>) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: variables.clone(),
    }
    .load(source)
    .unwrap();
    let mut executor_config = config.clone();
    executor_config.router_settings.routing_strategy = None;
    Arc::new(startup::with_executor(&config, &executor_config, variables))
}

fn fixture(strategy: &str) -> (Arc<ServerState>, Serving<Vec<Request>>) {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        ANSWER_JSON,
    );
    let upstream = serve_each(vec![answer.clone(), answer]).unwrap();
    let api_base = format!("http://{}/v1", upstream.address);
    let source = BASE_CONFIG
        .replace("simple-shuffle", strategy)
        .replace("http://127.0.0.1:1/v1", &api_base);
    let mut variables = environment();
    variables.insert("OPENAI_BASE_URL".to_owned(), api_base);
    let state = configured(&source, &variables);
    assert!(install_router(&state, false));
    (state, upstream)
}

async fn assert_pick(completion: &RouterCompletion, expected: &str) {
    let request = chat_request();
    let messages = request.get("messages").unwrap();
    let selection = Selection("chat", messages, None, &request, None, None);
    let picked = completion
        .parts
        .routing
        .select_sync(&selection)
        .await
        .unwrap();
    assert_eq!(
        picked.model_info.get("id"),
        Some(&Json::Text(expected.to_owned()))
    );
    let body = response_body(completion.acompletion(request, None, None).await.unwrap());
    assert_eq!(hidden_model_id(&body), Some(expected));
}

fn assert_requests(upstream: Serving<Vec<Request>>) {
    let sent = upstream.finish().unwrap();
    let models: Vec<_> = sent
        .iter()
        .map(|request| model_of(&json_request(&request.body)))
        .collect();
    assert_eq!(models, ["gpt-4o-mini", "gpt-4o"]);
}

#[rstest]
#[case::default("least-busy")]
#[case::routing_group(
    "simple-shuffle\n  routing_groups: [{group_name: busy, models: [chat], routing_strategy: least-busy}]"
)]
#[tokio::test]
async fn strategy_seeded_least_busy(#[case] strategy: &str) {
    let (state, upstream) = fixture(strategy);
    let completion = router_completion(&state).unwrap().completion;
    let busy = state.routing.services().least_busy().unwrap();
    let held = busy
        .pre_call(&AttemptFacts {
            model_group: Some("chat"),
            deployment_id: Some("dep-one"),
            call_type: Some("acompletion"),
        })
        .await
        .unwrap()
        .call
        .unwrap();
    assert_pick(&completion, "dep-two").await;
    assert!(held.release().await.is_none());
    assert_pick(&completion, "dep-one").await;
    assert_requests(upstream);
}

#[tokio::test]
async fn strategy_seeded_latency() {
    let (state, upstream) = fixture("latency-based-routing");
    let completion = router_completion(&state).unwrap().completion;
    let latency = state
        .token_limits
        .as_ref()
        .unwrap()
        .strategies
        .latency
        .get()
        .unwrap();
    record(latency, "dep-one", Decimal::TEN);
    record(latency, "dep-two", Decimal::ONE);
    assert_pick(&completion, "dep-two").await;
    record(latency, "dep-two", Decimal::from(30_i64));
    assert_pick(&completion, "dep-one").await;
    assert_requests(upstream);
}

pub(crate) fn record(latency: &LatencyObservations, id: &str, seconds: Decimal) {
    latency
        .record_success(&SuccessEvent {
            call_type: Some("acompletion"),
            channels: RequestChannels {
                litellm_metadata: Channel::Absent,
                metadata: Channel::Present(Some("chat")),
            },
            deployment_id: Some(id),
            stream: false,
            start_time: Decimal::ZERO,
            end_time: seconds,
            completion_start_time: None,
            usage: None,
        })
        .unwrap();
}
