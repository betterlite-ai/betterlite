use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_MASTER_KEY_ALIAS;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;

use super::hosted::{UPSTREAM, loaded};
use super::{PATH, error_body, error_param_is_null, error_text, request};
use crate::app::inference::handler_hooks::tests::limiter_refusal;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged};
use crate::routes::rerank;
use crate::state::ServerState;

const CALL_ID: &str = "rerank-call";
const BODY: &str =
    r#"{"model":"rank","query":"q","documents":["a","b"],"litellm_call_id":"spoofed"}"#;
const HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];

pub(super) fn gateway(address: SocketAddr) -> (Router, Arc<ServerState>, TestProxyLogging) {
    let source = format!(
        "model_list:\n  - model_name: rank\n    model_info: {{id: rank-one}}\n    litellm_params:\n      model: hosted_vllm/test-rerank\n      api_base: http://{address}\nrouter_settings:\n  num_retries: 0\n"
    );
    let (config, executor, mut shared) = loaded(&source);
    let test = proxy_logging().unwrap();
    shared.proxy_logging = Arc::clone(&test.logging);
    shared
        .router
        .install_from_config(&config, false, RouterConstruction::default())
        .unwrap();
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let app = rerank::routes(&state).layer(Extension(master_caller()));
    (app, state, test)
}

#[tokio::test]
async fn handler_hooks_see_key_metadata_before_reranking() {
    let upstream = serve(reply("200 OK", &HEADERS, UPSTREAM), Duration::ZERO).unwrap();
    let (app, state, test) = gateway(upstream.address);
    let exchange = exchanged(app, request(PATH, BODY, Some(CALL_ID)), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let seen = test.hooks.pre_call_data();
    assert_eq!(seen.len(), 1);
    let data = seen[0].as_ref().unwrap();
    assert_eq!(data["litellm_call_id"], CALL_ID);
    assert_eq!(
        data["metadata"]["user_api_key_hash"],
        LITELLM_PROXY_MASTER_KEY_ALIAS
    );
    assert_eq!(data["query"], "q");
    drain_tasks(&state).await;
}

#[tokio::test]
async fn handler_hooks_refusal_skips_rerank_and_ignores_the_replacement() {
    let upstream = serve(reply("200 OK", &HEADERS, UPSTREAM), Duration::ZERO).unwrap();
    let (app, state, test) = gateway(upstream.address);
    test.hooks.set_pre_call(Err(ProxyHookError::Http {
        status: 403,
        detail: String::from("blocked query"),
    }));
    test.hooks.set_failure(Some(HttpException {
        status: 418,
        detail: String::from("replacement"),
    }));
    let exchange = exchanged(app, request(PATH, BODY, Some(CALL_ID)), upstream).await;
    assert_eq!(exchange.status, StatusCode::FORBIDDEN, "{}", exchange.body);
    assert_eq!(exchange.headers["x-litellm-call-id"], CALL_ID);
    let error = error_body(exchange.body.as_bytes());
    assert_eq!(error_text(&error, "message"), "403: blocked query");
    assert_eq!(error_text(&error, "type"), "permission_error");
    assert_eq!(error_text(&error, "code"), "403");
    assert!(error_param_is_null(&error));
    assert!(exchange.sent.is_empty());
    assert_eq!(test.hooks.calls().failures, 1);
    drain_tasks(&state).await;
    assert!(test.statuses.statuses().is_empty());
}

#[rstest]
#[case::dynamic("null")]
#[case::unknown_descriptor(r#"{"retry-after":"1","x-litellm-priority":"default"}"#)]
#[tokio::test]
async fn handler_hooks_wrap_rerank_limits_with_only_the_call_id(#[case] headers: &str) {
    let upstream = serve(reply("200 OK", &HEADERS, UPSTREAM), Duration::ZERO).unwrap();
    let (app, state, test) = gateway(upstream.address);
    test.hooks.set_pre_call(Err(limiter_refusal(headers)));
    let exchange = exchanged(app, request(PATH, BODY, Some(CALL_ID)), upstream).await;
    assert_eq!(exchange.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(exchange.headers["x-litellm-call-id"], CALL_ID);
    assert!(!exchange.headers.contains_key("retry-after"));
    assert!(!exchange.headers.contains_key("x-litellm-priority"));
    let error = error_body(exchange.body.as_bytes());
    assert_eq!(error_text(&error, "message"), "limited");
    assert_eq!(error_text(&error, "type"), "throttling_error");
    assert_eq!(error_text(&error, "code"), "429");
    assert!(error_param_is_null(&error));
    assert!(exchange.sent.is_empty());
    assert_eq!(test.hooks.calls().failures, 1);
    drain_tasks(&state).await;
}

#[tokio::test]
async fn handler_hooks_send_the_edited_query_and_write_success_alone() {
    let upstream = serve(reply("200 OK", &HEADERS, UPSTREAM), Duration::ZERO).unwrap();
    let (app, state, test) = gateway(upstream.address);
    let edited = r#"{"model":"rank","query":"masked","documents":["a","b"],"metadata":{"applied_guardrails":["filter"]}}"#;
    test.hooks
        .set_pre_call(Ok(Some(serde_json::from_str(edited).unwrap())));
    let exchange = exchanged(app, request(PATH, BODY, Some(CALL_ID)), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(exchange.sent.contains("masked"), "{}", exchange.sent);
    assert_eq!(exchange.headers["x-litellm-applied-guardrails"], "filter");
    drain_tasks(&state).await;
    assert_eq!(
        test.statuses.statuses(),
        [(String::from(CALL_ID), RequestStatus::Success)]
    );
    let calls = test.hooks.calls();
    assert_eq!(calls.pre_calls, 1);
    assert_eq!(calls.headers, 0);
    assert_eq!(calls.successes, 0);
    assert_eq!(calls.failures, 0);
}

#[tokio::test]
async fn handler_hooks_rerank_upstream_500_reports_one_failure() {
    let failure = reply(
        "500 Internal Server Error",
        &HEADERS,
        r#"{"error":"broken"}"#,
    );
    let upstream = serve(failure, Duration::ZERO).unwrap();
    let (app, state, test) = gateway(upstream.address);
    let exchange = exchanged(app, request(PATH, BODY, Some(CALL_ID)), upstream).await;
    assert!(exchange.status.is_server_error(), "{}", exchange.body);
    assert!(exchange.sent.contains("test-rerank"), "{}", exchange.sent);
    assert_eq!(test.hooks.calls().failures, 1);
    drain_tasks(&state).await;
    assert!(test.statuses.statuses().is_empty());
}
