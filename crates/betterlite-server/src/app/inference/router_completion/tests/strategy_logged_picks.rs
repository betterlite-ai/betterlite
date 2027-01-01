use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderName, StatusCode, header};
use axum::routing::post;
use betterlite_router::least_busy::identity::request_count_key;
use futures_util::future::join;
use tokio::sync::Semaphore;
use tokio::time::sleep;

use super::install_router;
use super::strategy_seeded_picks::LATENCY_CALLS;
use crate::app::inference::tests::booted_proxy::{
    ANSWER, Answer, CHAT, POLL, POLLS, Proxy, boot, chat, header_text, key, open, provider_calls,
    read, stop,
};

// two deployments of group chat on the one provider, told apart by the model the gateway sends
const TWO_DEPLOYMENTS: &str = "general_settings:\n  master_key: sk-logged-master\nmodel_list:\n  - model_name: chat\n    model_info:\n      id: dep-first\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: '{{upstream}}'\n      api_key: oracle-key\n  - model_name: chat\n    model_info:\n      id: dep-second\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: '{{upstream}}'\n      api_key: oracle-key\nrouter_settings:\n  routing_strategy: {strategy}\n  num_retries: 0\n";
const BODY: &str = r#"{"model":"chat","messages":[{"role":"user","content":"hi"}]}"#;
const FIRST: &str = "dep-first";
const SECOND: &str = "dep-second";
const MODEL_ID: &str = "x-litellm-model-id";
// the slow deployment answers after this long, so its per-token latency stays above the fast one's
const SLOW: Duration = Duration::from_millis(300);

// gpt-4o-mini answers at once; gpt-4o waits for a permit the test hands out, or for SLOW when the gate is open
async fn provider(
    State(gate): State<Arc<Semaphore>>,
    body: String,
) -> ([(HeaderName, &'static str); 1], &'static str) {
    if !body.contains("gpt-4o-mini") {
        let _permit = gate.acquire().await.unwrap();
        sleep(SLOW).await;
    }
    ([(header::CONTENT_TYPE, "application/json")], ANSWER)
}

async fn booted(strategy: &str, gate: &Arc<Semaphore>) -> Proxy {
    let upstream = Router::new()
        .route(CHAT, post(provider))
        .with_state(Arc::clone(gate));
    let config = TWO_DEPLOYMENTS.replace("{strategy}", strategy);
    let proxy = Box::pin(boot(&config, &[], key("{}"), upstream)).await;
    assert!(install_router(&proxy.state, false));
    proxy
}

// the in-flight counts of both deployments, as the least-busy pick reads them
fn in_flight(proxy: &Proxy) -> Vec<Option<i64>> {
    let service = proxy.state.routing.services().least_busy().unwrap();
    let keys = [
        request_count_key("chat", FIRST).unwrap(),
        request_count_key("chat", SECOND).unwrap(),
    ];
    service.local_count_values(&keys).unwrap()
}

fn picked(answer: &Answer) -> &str {
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    header_text(answer, MODEL_ID).unwrap()
}

// the first call's pre-call counts it while its provider call is held open, so the second call goes to the idle deployment and both outcomes release their counts
#[tokio::test]
async fn strategy_logged_least_busy_sends_the_next_call_to_the_idle_deployment() {
    let gate = Arc::new(Semaphore::new(0));
    let proxy = booted("least-busy", &gate).await;
    let held = async { read(open(proxy.router.clone(), CHAT, BODY).await).await };
    let second = async {
        for _poll in 0..POLLS {
            if provider_calls(&proxy) == 1 {
                break;
            }
            sleep(POLL).await;
        }
        assert_eq!(in_flight(&proxy)[0], Some(1_i64));
        let answer = chat(&proxy, BODY).await;
        gate.add_permits(1);
        answer
    };
    let (first, next) = join(held, second).await;
    assert_eq!(picked(&first), FIRST);
    assert_eq!(picked(&next), SECOND);
    for _poll in 0..POLLS {
        if in_flight(&proxy) == vec![Some(0_i64), Some(0_i64)] {
            break;
        }
        sleep(POLL).await;
    }
    assert_eq!(in_flight(&proxy), vec![Some(0_i64), Some(0_i64)]);
    stop(&proxy).await;
}

// the latency samples of the deployments a routed call reached, as the success logging left them
fn sampled(proxy: &Proxy) -> usize {
    let runtime = proxy.state.token_limits.as_ref().unwrap();
    let observations = runtime.strategies.latency.as_ref().unwrap();
    observations.samples("chat").unwrap().deployments.len()
}

async fn sampled_after_call(proxy: &Proxy, expected: usize) {
    let answer = chat(proxy, BODY).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    for _poll in 0..POLLS {
        if sampled(proxy) == expected {
            return;
        }
        sleep(POLL).await;
    }
    assert_eq!(sampled(proxy), expected);
}

// an unseen deployment reads as latency 0, so two calls sample both, and then the logged latencies send every call to the fast one
#[tokio::test]
async fn strategy_logged_latency_sends_every_call_to_the_fastest_deployment() {
    let gate = Arc::new(Semaphore::new(Semaphore::MAX_PERMITS));
    let proxy = booted("latency-based-routing", &gate).await;
    sampled_after_call(&proxy, 1).await;
    sampled_after_call(&proxy, 2).await;
    for _call in 0..LATENCY_CALLS {
        let answer = chat(&proxy, BODY).await;
        assert_eq!(picked(&answer), SECOND);
    }
    stop(&proxy).await;
}
