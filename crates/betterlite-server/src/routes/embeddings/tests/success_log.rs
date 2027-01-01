use std::sync::Arc;
use std::time::Duration;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use rstest::rstest;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use super::EMBEDDING_ANSWER;
use crate::app::inference::success_logging::tests::guarded::guard_post_call;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::cache_settings_update::manager::CacheParams;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, posted};
use crate::routes::embeddings::tests::router_logging_calls::routed_app;
use crate::state::ServerState;

const EMBEDDING_MODEL: &str = "openai/text-embedding-3-small";
const ASKED: &str = r#"{"model":"routed","input":"hi"}"#;
const CACHED: &str = r#"{"model":"routed","input":"hi","caching":true}"#;
const FIRST_INPUT: &str = r#"{"model":"routed","input":["first"],"caching":true}"#;
const BOTH_INPUTS: &str = r#"{"model":"routed","input":["first","second"],"caching":true}"#;
const SECOND_ANSWER: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.2],"index":0}],"model":"embed","usage":{"prompt_tokens":7,"total_tokens":7}}"#;

// the in-memory cache /cache/settings opens, which a stepped call with caching on reads and stores
fn open_local_cache(state: &ServerState) {
    let params: CacheParams = serde_json::from_str(r#"{"type": "local"}"#).unwrap();
    let opened = state.shared.cache_reinit.init_cache_usage(&params).unwrap();
    assert!(opened.is_none());
}

#[tokio::test]
async fn embeddings_log_served_call_reaches_the_logger_once_with_the_call_id() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        EMBEDDING_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = routed_app(EMBEDDING_MODEL, upstream.address, "").await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/embeddings", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "client-call");
    let response: JsonValue = serde_json::to_value(&logged[0].response).unwrap();
    assert_eq!(response["usage"]["total_tokens"], 1_i64);
}

#[tokio::test]
async fn embeddings_log_upstream_500_logs_one_failure_and_runs_the_failure_hook_once() {
    let answer = reply(
        "500 Internal Server Error",
        &[("content-type", "application/json")],
        r#"{"error":{"message":"boom","type":"server_error"}}"#,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = routed_app(EMBEDDING_MODEL, upstream.address, "").await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let failures = record_failures(&state);
    let exchange = exchanged(app, posted("/v1/embeddings", ASKED), upstream).await;
    assert!(!exchange.status.is_success(), "{}", exchange.body);
    drain_tasks(&state).await;
    assert!(seen.logged().is_empty());
    assert_eq!(failures.call_ids(), vec![Some("client-call".to_owned())]);
    assert_eq!(test.hooks.calls().failures, 1_usize);
    // the route step hands the hook the request's own logging object
    assert_eq!(test.hooks.failure_logging().len(), 1_usize);
}

#[rstest]
#[case::guarded_hook_ok(true, true, 1)]
#[case::guarded_hook_raises(true, false, 0)]
#[case::unguarded_hook_raises(false, false, 1)]
#[tokio::test]
async fn embeddings_log_waits_for_the_post_call_hook_when_a_guardrail_defers_it(
    #[case] guarded: bool,
    #[case] hook_ok: bool,
    #[case] logged: usize,
) {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        EMBEDDING_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = routed_app(EMBEDDING_MODEL, upstream.address, "").await;
    guard_post_call(&test.logging, guarded);
    if !hook_ok {
        test.hooks
            .set_success(Err(ProxyHookError::Other(String::from("blocked"))));
    }
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/embeddings", ASKED), upstream).await;
    assert_eq!(exchange.status.is_success(), hook_ok, "{}", exchange.body);
    drain_tasks(&state).await;
    assert_eq!(seen.logged().len(), logged);
}

// a deferring guardrail whose hook raises drops the miss's log, while the hit logged before its hook ran
#[rstest]
#[case::unguarded_hook_ok(false, true, 2_usize)]
#[case::guarded_hook_raises(true, false, 1_usize)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embeddings_log_complete_cache_hit_logs_once_as_a_free_cache_hit(
    #[case] guarded: bool,
    #[case] hook_ok: bool,
    #[case] logs: usize,
) {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        EMBEDDING_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = routed_app(EMBEDDING_MODEL, upstream.address, "").await;
    open_local_cache(&state);
    guard_post_call(&test.logging, guarded);
    if !hook_ok {
        test.hooks
            .set_success(Err(ProxyHookError::Other(String::from("blocked"))));
    }
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let first = exchanged(app.clone(), posted("/v1/embeddings", CACHED), upstream).await;
    assert_eq!(first.status.is_success(), hook_ok, "{}", first.body);
    state.shared.cache_writes.wait_idle().await;
    // the upstream answered once and is gone, so only the cache can answer the repeat
    let repeat = app.oneshot(posted("/v1/embeddings", CACHED)).await.unwrap();
    assert_eq!(repeat.status().is_success(), hook_ok);
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), logs);
    let hits: Vec<_> = logged
        .iter()
        .filter(|event| event.cache_hit == Some(true))
        .collect();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].call_id, "client-call");
    assert_eq!(hits[0].response_cost, Decimal::ZERO);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embeddings_log_partial_cache_hit_logs_the_provider_result_before_the_merge() {
    let headers = [("content-type", "application/json")];
    let answers = vec![
        reply("200 OK", &headers, EMBEDDING_ANSWER),
        reply("200 OK", &headers, SECOND_ANSWER),
    ];
    let upstream = serve_each(answers).unwrap();
    let (app, state, _test) = routed_app(EMBEDDING_MODEL, upstream.address, "").await;
    open_local_cache(&state);
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let first = app
        .clone()
        .oneshot(posted("/v1/embeddings", FIRST_INPUT))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    state.shared.cache_writes.wait_idle().await;
    let merged = app
        .oneshot(posted("/v1/embeddings", BOTH_INPUTS))
        .await
        .unwrap();
    assert_eq!(merged.status(), StatusCode::OK);
    let bytes = to_bytes(merged.into_body(), usize::MAX).await.unwrap();
    let answered: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answered["data"].as_array().map(Vec::len), Some(2_usize));
    drain_tasks(&state).await;
    let sent = upstream.finish().unwrap();
    assert!(!sent[1].body.contains("first"), "{}", sent[1].body);
    let responses: Vec<JsonValue> = seen
        .logged()
        .iter()
        .map(|event| serde_json::to_value(&event.response).unwrap())
        .collect();
    assert_eq!(responses.len(), 2);
    // the second call logs the provider's one embedding and usage, not the merged pair
    let provider = responses
        .iter()
        .find(|response| response["usage"]["total_tokens"] == 7_u64)
        .unwrap();
    assert_eq!(provider["data"].as_array().map(Vec::len), Some(1_usize));
}
