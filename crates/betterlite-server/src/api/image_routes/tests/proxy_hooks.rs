use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::reply::reply as http_reply;
use betterlite_http_fixture::server::{Serving, serve};

use super::*;
use crate::app::inference::router_completion::tests::install_router;
use crate::app::inference::success_logging::tests::scripted::ScriptedHooks;
use crate::failure_hook::ports::RequestStatus;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::TestProxyLogging;
use crate::routes::chat::call_hooks::tests::{
    Exchanged, drain_tasks, exchanged, hooked_app, posted,
};

const GENERATION: &str = r#"{"model":"routed","prompt":"a cat"}"#;
const HOOKED: &str = r#"{"created":2,"data":[{"url":"https://hooked.example/cat.png"}]}"#;
const NO_RETRIES: &str = "router_settings:\n  num_retries: 0\n";

// the booted gateway over one dall-e-2 deployment, with the router the startup installs
async fn gateway(
    status: &str,
    body: &str,
) -> (Router, Arc<ServerState>, TestProxyLogging, Serving) {
    let upstream = serve(
        http_reply(status, &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let (app, state, test) = hooked_app("openai/dall-e-2", upstream.address, NO_RETRIES).await;
    assert!(install_router(&state, false));
    (app, state, test, upstream)
}

fn edit_posted() -> Request<Body> {
    let (content_type, body) = multipart(&[
        ("model", None, "routed"),
        ("prompt", None, "a hat"),
        ("image", Some("cat.png"), "abc"),
    ]);
    Request::post("/v1/images/edits")
        .header("content-type", content_type)
        .header("x-litellm-call-id", "client-call")
        .body(Body::from(body))
        .unwrap()
}

fn successes(test: &TestProxyLogging) -> usize {
    let statuses = test.statuses.statuses();
    statuses
        .iter()
        .filter(|(id, status)| id == "client-call" && *status == RequestStatus::Success)
        .count()
}

fn refusal() -> ProxyHookError {
    ProxyHookError::Http {
        status: 403,
        detail: String::from("the hook refused"),
    }
}

fn assert_refused(exchange: &Exchanged) {
    assert_eq!(exchange.status.as_u16(), 403, "{}", exchange.body);
    assert!(
        exchange.body.contains("the hook refused"),
        "{}",
        exchange.body
    );
}

#[tokio::test]
async fn proxy_hooks_generation_answers_the_hooked_body_and_header() {
    let (app, state, test, upstream) = gateway("200 OK", ANSWER).await;
    test.hooks
        .set_success(Ok(serde_json::from_str(HOOKED).unwrap()));
    test.hooks.set_headers(BTreeMap::from([(
        String::from("x-image-hook"),
        String::from("set"),
    )]));
    let exchange = exchanged(app, posted("/v1/images/generations", GENERATION), upstream).await;
    assert_eq!(exchange.status.as_u16(), 200, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["data"][0]["url"], "https://hooked.example/cat.png");
    assert_eq!(
        header_of(&exchange.headers, "x-image-hook").as_deref(),
        Some("set")
    );
    drain_tasks(&state).await;
    let calls = test.hooks.calls();
    assert_eq!((calls.successes, calls.headers, calls.failures), (1, 1, 0));
    // image generation never calls during_call_hook
    assert!(calls.during.is_empty());
    assert_eq!(successes(&test), 1);
}

#[tokio::test]
async fn proxy_hooks_generation_post_call_failure_runs_the_failure_hook_once() {
    let (app, state, test, upstream) = gateway("200 OK", ANSWER).await;
    test.hooks.set_success(Err(refusal()));
    let exchange = exchanged(app, posted("/v1/images/generations", GENERATION), upstream).await;
    assert_refused(&exchange);
    drain_tasks(&state).await;
    let calls = test.hooks.calls();
    assert_eq!((calls.failures, calls.headers), (1, 0));
    assert_eq!(test.hooks.handed_failures()[0].error, refusal());
}

#[tokio::test]
async fn proxy_hooks_generation_call_failure_runs_the_failure_hook_once() {
    let (app, state, test, upstream) = gateway("429 Too Many Requests", PROVIDER_LIMIT).await;
    let exchange = exchanged(app, posted("/v1/images/generations", GENERATION), upstream).await;
    assert_eq!(exchange.status.as_u16(), 429, "{}", exchange.body);
    drain_tasks(&state).await;
    let calls = test.hooks.calls();
    assert_eq!((calls.failures, calls.successes), (1, 0));
    assert_eq!(successes(&test), 0);
}

#[tokio::test]
async fn proxy_hooks_edit_runs_the_during_call_hook_as_aimage_edit() {
    let (app, state, test, upstream) = gateway("200 OK", ANSWER).await;
    test.hooks.set_headers(BTreeMap::from([(
        String::from("x-image-hook"),
        String::from("edit"),
    )]));
    let exchange = exchanged(app, edit_posted(), upstream).await;
    assert_eq!(exchange.status.as_u16(), 200, "{}", exchange.body);
    assert_eq!(
        header_of(&exchange.headers, "x-image-hook").as_deref(),
        Some("edit")
    );
    drain_tasks(&state).await;
    let calls = test.hooks.calls();
    assert_eq!(calls.during, [HookCallType::Known(CallType::AimageEdit)]);
    assert_eq!((calls.successes, calls.failures), (1, 0));
    assert_eq!(successes(&test), 1);
}

#[tokio::test]
async fn proxy_hooks_edit_during_failure_answers_although_the_upstream_answered() {
    let (app, state, test, upstream) = gateway("200 OK", ANSWER).await;
    test.hooks.set_during(Err(refusal()));
    // the hook answers after the upstream did, so the call's 200 is already in hand when the refusal wins
    let slow = ScriptedHooks {
        inner: Arc::clone(&test.hooks),
        during_delay: Duration::from_millis(300),
        guardrail_entry: None,
    };
    install_hooks_service(&test.logging, Arc::new(slow));
    let exchange = exchanged(app, edit_posted(), upstream).await;
    assert_refused(&exchange);
    assert!(!exchange.sent.is_empty());
    drain_tasks(&state).await;
    let calls = test.hooks.calls();
    assert_eq!((calls.failures, calls.successes), (1, 0));
    assert_eq!(successes(&test), 0);
}

#[tokio::test]
async fn proxy_hooks_edit_post_call_failure_runs_the_failure_hook_once() {
    let (app, state, test, upstream) = gateway("200 OK", ANSWER).await;
    test.hooks.set_success(Err(refusal()));
    let exchange = exchanged(app, edit_posted(), upstream).await;
    assert_refused(&exchange);
    drain_tasks(&state).await;
    let calls = test.hooks.calls();
    assert_eq!((calls.failures, calls.successes, calls.headers), (1, 1, 0));
}

#[tokio::test]
async fn proxy_hooks_edit_call_failure_runs_the_failure_hook_once() {
    let (app, state, test, upstream) = gateway("429 Too Many Requests", PROVIDER_LIMIT).await;
    let exchange = exchanged(app, edit_posted(), upstream).await;
    assert_eq!(exchange.status.as_u16(), 429, "{}", exchange.body);
    drain_tasks(&state).await;
    let calls = test.hooks.calls();
    assert_eq!(calls.during, [HookCallType::Known(CallType::AimageEdit)]);
    assert_eq!((calls.failures, calls.successes), (1, 0));
}
