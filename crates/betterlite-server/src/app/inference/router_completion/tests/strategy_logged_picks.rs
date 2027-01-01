use std::net::SocketAddr;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_router::least_busy::identity::request_count_key;
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_sdk::router_completion::types::AsyncAnswer;
use futures_util::future::join;
use rstest::rstest;
use tokio::time::sleep;

use super::strategy_seeded_picks::{LATENCY_CALLS, answer, called, two_deployments};
use super::{CHUNK_JSON, chat_request, chunk_content, install_router, stream_request};
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::tests::booted_proxy::{
    ANSWER, Answer, CHAT, POLL, POLLS, Proxy, answering, boot, chat, header_text, key, open, read,
    stop,
};

const BODY: &str = r#"{"model":"chat","messages":[{"role":"user","content":"hi"}]}"#;
const MODEL_ID: &str = "x-litellm-model-id";
const REFUSAL: &str = r#"{"error":{"message":"upstream refused","type":"invalid_request_error"}}"#;
// the held deployment answers after this long, so the first call is still in flight when the second is picked
const HELD: Duration = Duration::from_secs(1);
// the slow deployment's pause, well above the per-token latency of an immediate answer
const SLOW: Duration = Duration::from_millis(300);

// the gateway as the binary serves it, under the strategy, with both deployments on mock upstreams; the booted provider is never called
async fn booted(strategy: &str, suffix: &str, first: SocketAddr, second: SocketAddr) -> Proxy {
    let config = format!(
        "general_settings:\n  master_key: sk-logged-master\n{}",
        two_deployments(strategy, suffix, first, second)
    );
    let proxy = Box::pin(boot(&config, &[], key("{}"), answering(ANSWER))).await;
    assert!(install_router(&proxy.state, false));
    proxy
}

// the in-flight counts of both deployments, as the least-busy pick reads them
fn in_flight(proxy: &Proxy) -> Vec<Option<i64>> {
    let service = proxy.state.routing.services().least_busy().unwrap();
    let keys = [
        request_count_key("chat", "dep-first-logged").unwrap(),
        request_count_key("chat", "dep-second-logged").unwrap(),
    ];
    service.local_count_values(&keys).unwrap()
}

// waits until the leading in-flight counts read as expected, since the outcome hooks run after the reply
async fn counts_settle(proxy: &Proxy, expected: &[Option<i64>]) {
    for _poll in 0..POLLS {
        if in_flight(proxy).starts_with(expected) {
            return;
        }
        sleep(POLL).await;
    }
    assert_eq!(in_flight(proxy)[..expected.len()], *expected);
}

fn picked(answer: &Answer) -> &str {
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    header_text(answer, MODEL_ID).unwrap()
}

// the deployment each of the given number of calls answered from, one after another
async fn picks(proxy: &Proxy, calls: usize) -> Vec<String> {
    let mut deployments = Vec::new();
    for _call in 0..calls {
        let routed = chat(proxy, BODY).await;
        deployments.push(picked(&routed).to_owned());
    }
    deployments
}

// the first call's pre-call counts it while its upstream holds the answer, so the second goes to the idle deployment, and both outcomes release their counts
#[tokio::test]
async fn strategy_logged_least_busy_sends_the_next_call_to_the_idle_deployment() {
    let first = serve(answer(), HELD).unwrap();
    let second = serve(answer(), Duration::ZERO).unwrap();
    let proxy = booted("least-busy", "logged", first.address, second.address).await;
    let held = async { read(open(proxy.router.clone(), CHAT, BODY).await).await };
    let next = async {
        counts_settle(&proxy, &[Some(1_i64)]).await;
        chat(&proxy, BODY).await
    };
    let (first_answer, next_answer) = join(held, next).await;
    assert_eq!(picked(&first_answer), "dep-first-logged");
    assert_eq!(picked(&next_answer), "dep-second-logged");
    counts_settle(&proxy, &[Some(0_i64), Some(0_i64)]).await;
    assert!(called(first));
    assert!(called(second));
    stop(&proxy).await;
}

// a classifier or judge call hands the router no logging object, so the attempt opens its own, counts itself and releases the count on its success or failure
#[rstest]
#[case::served(answer(), true)]
#[case::refused(reply("400 Bad Request", &[("content-type", "application/json")], REFUSAL), false)]
#[tokio::test]
async fn strategy_logged_least_busy_releases_a_call_without_a_logging_handle(
    #[case] upstream_reply: Vec<u8>,
    #[case] served: bool,
) {
    let first = serve(upstream_reply, Duration::ZERO).unwrap();
    let second = serve(answer(), Duration::ZERO).unwrap();
    let proxy = booted("least-busy", "logged", first.address, second.address).await;
    let completion = router_completion(&proxy.state).unwrap().completion;
    let outcome = completion.acompletion(chat_request(), None, None).await;
    assert_eq!(outcome.is_ok(), served);
    counts_settle(&proxy, &[Some(0_i64), None]).await;
    assert!(called(first));
    assert!(!called(second));
    stop(&proxy).await;
}

#[tokio::test]
async fn strategy_logged_least_busy_releases_a_stream_without_a_logging_handle() {
    let events = format!("data: {CHUNK_JSON}\n\ndata: [DONE]\n\n");
    let upstream = reply("200 OK", &[("content-type", "text/event-stream")], &events);
    let first = serve(upstream, Duration::ZERO).unwrap();
    let second = serve(answer(), Duration::ZERO).unwrap();
    let proxy = booted("least-busy", "logged", first.address, second.address).await;
    let completion = router_completion(&proxy.state).unwrap().completion;
    let outcome = completion
        .acompletion(stream_request(), None, None)
        .await
        .unwrap();
    let AsyncAnswer::Stream(mut stream) = outcome else {
        panic!("the completion returned a plain response");
    };
    let chunk = stream.next_chunk().await.unwrap().unwrap();
    assert_eq!(chunk_content(&chunk).as_deref(), Some("hi"));
    stream.close().await;
    counts_settle(&proxy, &[Some(0_i64), None]).await;
    assert!(called(first));
    assert!(!called(second));
    stop(&proxy).await;
}

// how many deployments of group chat the success logging has sampled
fn sampled(proxy: &Proxy) -> usize {
    let runtime = proxy.state.token_limits.as_ref().unwrap();
    let observations = runtime.strategies.latency.as_ref().unwrap();
    observations.samples("chat").unwrap().deployments.len()
}

async fn sampled_after_call(proxy: &Proxy, expected: usize) {
    let routed = chat(proxy, BODY).await;
    assert_eq!(routed.status, StatusCode::OK, "{}", routed.text);
    for _poll in 0..POLLS {
        if sampled(proxy) == expected {
            return;
        }
        sleep(POLL).await;
    }
    assert_eq!(sampled(proxy), expected);
}

// an unseen deployment reads as latency 0, so two calls sample both, and the latencies the real calls logged then send every call to the fast one
#[tokio::test]
async fn strategy_logged_latency_sends_every_call_to_the_fastest_deployment() {
    let slow = serve(answer(), SLOW).unwrap();
    // one sampling call and every later pick reach the fast deployment
    let answers = LATENCY_CALLS.checked_add(1).unwrap();
    let fast = serve_each(vec![answer(); answers]).unwrap();
    let proxy = booted("latency-based-routing", "timed", slow.address, fast.address).await;
    sampled_after_call(&proxy, 1).await;
    sampled_after_call(&proxy, 2).await;
    assert_eq!(
        picks(&proxy, LATENCY_CALLS).await,
        vec!["dep-second-timed".to_owned(); LATENCY_CALLS]
    );
    assert!(called(slow));
    assert_eq!(fast.finish().unwrap().len(), answers);
    stop(&proxy).await;
}
