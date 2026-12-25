#![cfg(test)]

pub(crate) mod standalone;

use std::time::Duration;

use axum::http::{HeaderValue, StatusCode};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::app::inference::evals::tests::{
    blocking_guardrail, capture, guardrail_settings, install_guardrail,
};
use crate::proxy_logging::state::callbacks::add_guardrail_callbacks;
use crate::routes::chat::call_hooks::tests::{exchanged, hooked_app, posted};
use crate::state::ServerState;

const MODEL: &str = "openai/gpt-4o-mini";
const ANSWER: &str = r#"{"id":"c1","object":"chat.completion","created":7,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#;
// the messages route bridges an openai deployment over chat completions only with this setting, so every route here answers from one chat upstream
const ALIASES: &str = "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\n  model_alias_map:\n    asked: routed\n";
const CHAT_BRIDGE: &str =
    "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\n";
// the blocked_reason the evals harness's guardrail server answers
const DENIED: &str = "eval policy denied";
// the compact route's processor is not built yet, so it answers a pre-call failure with its own 500
const NOT_BUILT: &str = "processor is not built yet";
const SCAN: &str = "POST /beta/litellm_basic_guardrail_api HTTP/1.1";
const RESPONSES: &str = r#"{"model":"routed","input":"forbidden"}"#;
const MESSAGES: &str =
    r#"{"model":"routed","max_tokens":16,"messages":[{"role":"user","content":"forbidden"}]}"#;
const IMAGES: &str = r#"{"model":"routed","prompt":"forbidden"}"#;
const HELLO: &str =
    r#"{"model":"routed","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#;
const COMPACT: &str = r#"{"model":"routed","max_tokens":16,"context_management":{"edits":[{"type":"compact_20260112","trigger":{"type":"input_tokens","value":10}}]},"messages":[{"role":"user","content":"hello"}]}"#;
const TRIGGER_FLOOR: &str =
    "context_management.compact_20260112.trigger.value must be at least 50000 tokens";
const REQUEST_ID: &str = "req-context";

// the standalone step ran no guardrail, so only the production step sends the configured generic_guardrail_api scan and answers its block
#[rstest]
#[case::responses("/v1/responses", RESPONSES, StatusCode::BAD_REQUEST, DENIED)]
#[case::messages("/v1/messages", MESSAGES, StatusCode::BAD_REQUEST, DENIED)]
#[case::image_generation("/v1/images/generations", IMAGES, StatusCode::BAD_REQUEST, DENIED)]
#[case::compact(
    "/v1/responses/compact",
    RESPONSES,
    StatusCode::INTERNAL_SERVER_ERROR,
    NOT_BUILT
)]
#[tokio::test]
async fn a_configured_guardrail_blocks_the_route(
    #[case] path: &str,
    #[case] body: &str,
    #[case] status: StatusCode,
    #[case] answer: &str,
) {
    let guardrail = blocking_guardrail();
    let reply_body = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(reply_body, Duration::ZERO).unwrap();
    let settings = guardrail_settings(guardrail.address);
    let (app, state, _test) = hooked_app(MODEL, upstream.address, &settings).await;
    // hooked_app swapped in a recording logging, so it lists the server's guardrail classes the way the startup's logging does
    let classes = state.shared.guardrails.classes.callbacks();
    add_guardrail_callbacks(&state.shared.proxy_logging, classes);
    install_guardrail(&state).await;
    let exchange = exchanged(app, posted(path, body), upstream).await;
    assert_eq!(capture(guardrail).await.unwrap().line, SCAN);
    assert_eq!(exchange.status, status, "{}", exchange.body);
    assert!(exchange.body.contains(answer), "{}", exchange.body);
    assert!(exchange.sent.is_empty(), "{}", exchange.sent);
}

#[rstest]
#[case::responses("/v1/responses", r#"{"model":"asked","input":"hi"}"#)]
#[case::messages(
    "/v1/messages",
    r#"{"model":"asked","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#
)]
#[case::image_generation("/v1/images/generations", r#"{"model":"asked","prompt":"a cat"}"#)]
#[tokio::test]
async fn an_aliased_model_reaches_the_upstream_as_its_target(
    #[case] path: &str,
    #[case] body: &str,
) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app(MODEL, upstream.address, ALIASES).await;
    install_router(&state);
    let exchange = exchanged(app, posted(path, body), upstream).await;
    assert!(
        exchange.sent.contains(r#""model":"gpt-4o-mini""#),
        "{} {}",
        exchange.body,
        exchange.sent
    );
}

// llm_router is None until a router is installed, so the same app refuses the model first and routes it once the router is in
#[tokio::test]
async fn messages_reach_the_router_once_it_is_installed() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app(MODEL, upstream.address, CHAT_BRIDGE).await;
    let refused = app
        .clone()
        .oneshot(posted("/v1/messages", HELLO))
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    install_router(&state);
    let exchange = exchanged(app, posted("/v1/messages", HELLO), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(
        exchange.sent.contains(r#""model":"gpt-4o-mini""#),
        "{}",
        exchange.sent
    );
}

// the router re-raises the polyfill's trigger refusal unchanged, so the routed call answers its own 400 in Anthropic's shape before any provider call
#[tokio::test]
async fn a_context_error_keeps_its_status_through_the_router() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, recorded) = hooked_app(MODEL, upstream.address, CHAT_BRIDGE).await;
    install_router(&state);
    let mut request = posted("/v1/messages", COMPACT);
    request
        .headers_mut()
        .insert("x-request-id", HeaderValue::from_static(REQUEST_ID));
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(
        body.pointer("/type").and_then(JsonValue::as_str),
        Some("error")
    );
    assert_eq!(
        body.pointer("/error/type").and_then(JsonValue::as_str),
        Some("invalid_request_error")
    );
    assert_eq!(
        body.pointer("/request_id").and_then(JsonValue::as_str),
        Some(REQUEST_ID)
    );
    assert!(exchange.body.contains(TRIGGER_FLOOR), "{}", exchange.body);
    assert!(exchange.sent.is_empty(), "{}", exchange.sent);
    // LiteLLM's AnthropicContextManagementError branch answers a 4xx with no custom headers and runs no failure hook
    assert!(exchange.headers.get("x-litellm-call-id").is_none());
    assert_eq!(recorded.hooks.calls().failures, 0);
}

fn install_router(state: &ServerState) {
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    assert!(installed);
}
