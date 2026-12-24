#![cfg(test)]

pub(crate) mod standalone;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::routes::chat::call_hooks::tests::{exchanged, hooked_app, posted};
use crate::state::ServerState;

const MODEL: &str = "openai/gpt-4o-mini";
const ANSWER: &str = r#"{"id":"c1","object":"chat.completion","created":7,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#;
// the messages route bridges an openai deployment over chat completions only with this setting, so every route here answers from one chat upstream
const ALIASES: &str = "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\n  model_alias_map:\n    asked: routed\n";
const CHAT_BRIDGE: &str =
    "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\n";
const BLOCKED: &str = "the test guardrail blocked the request";
const RESPONSES: &str = r#"{"model":"routed","input":"forbidden"}"#;
const MESSAGES: &str =
    r#"{"model":"routed","max_tokens":16,"messages":[{"role":"user","content":"forbidden"}]}"#;
const IMAGES: &str = r#"{"model":"routed","prompt":"forbidden"}"#;
const HELLO: &str =
    r#"{"model":"routed","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#;

// a pre_call guardrail that refuses every request, the way B3680's content filter refuses "forbidden"
struct RefusingHooks;

impl ProxyHooks for RefusingHooks {
    fn pre_call_hook<'call>(
        &'call self,
        _call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        Box::pin(async {
            Err(ProxyHookError::Http {
                status: 400,
                detail: BLOCKED.to_owned(),
            })
        })
    }

    fn during_call_hook<'call>(
        &'call self,
        _call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        Box::pin(async { Ok(()) })
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        Box::pin(async move { Ok(call.response) })
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        _input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        Box::pin(async { None })
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        _call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(async { BTreeMap::new() })
    }

    fn set_prompt_templates(&self, _templates: Arc<dyn PromptTemplates>) {}
}

// the standalone step ran no ProxyLogging hook, so a route on it leaves the recording hooks at zero pre-calls
#[rstest]
#[case::responses("/v1/responses", RESPONSES)]
#[case::messages("/v1/messages", MESSAGES)]
#[case::image_generation("/v1/images/generations", IMAGES)]
#[case::compact("/v1/responses/compact", RESPONSES)]
#[tokio::test]
async fn each_route_runs_the_pre_call_hook(#[case] path: &str, #[case] body: &str) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app(MODEL, upstream.address, "").await;
    let exchange = exchanged(app, posted(path, body), upstream).await;
    assert_eq!(test.hooks.calls().pre_calls, 1_usize, "{}", exchange.body);
}

#[rstest]
#[case::responses("/v1/responses", RESPONSES)]
#[case::messages("/v1/messages", MESSAGES)]
#[case::image_generation("/v1/images/generations", IMAGES)]
#[tokio::test]
async fn a_refusing_pre_call_hook_blocks_the_route(#[case] path: &str, #[case] body: &str) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app(MODEL, upstream.address, "").await;
    install_hooks_service(&test.logging, Arc::new(RefusingHooks));
    let exchange = exchanged(app, posted(path, body), upstream).await;
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    assert!(exchange.body.contains(BLOCKED), "{}", exchange.body);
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

fn install_router(state: &ServerState) {
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    assert!(installed);
}
