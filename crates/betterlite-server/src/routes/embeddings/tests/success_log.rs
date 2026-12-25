use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;

use super::EMBEDDING_ANSWER;
use crate::app::inference::success_logging::tests::guarded::guard_post_call;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, posted};

const EMBEDDING_MODEL: &str = "openai/text-embedding-3-small";
const ASKED: &str = r#"{"model":"routed","input":"hi"}"#;

#[tokio::test]
async fn embeddings_log_served_call_reaches_the_logger_once_with_the_call_id() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        EMBEDDING_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app(EMBEDDING_MODEL, upstream.address, "").await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/embeddings", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "client-call");
    let response: JsonValue = serde_json::to_value(&logged[0].response).unwrap();
    assert_eq!(response["usage"]["total_tokens"], 1);
}

#[tokio::test]
async fn embeddings_log_upstream_500_never_reaches_the_success_logger() {
    let answer = reply(
        "500 Internal Server Error",
        &[("content-type", "application/json")],
        r#"{"error":{"message":"boom","type":"server_error"}}"#,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app(EMBEDDING_MODEL, upstream.address, "").await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let exchange = exchanged(app, posted("/v1/embeddings", ASKED), upstream).await;
    assert!(!exchange.status.is_success(), "{}", exchange.body);
    drain_tasks(&state).await;
    assert!(seen.logged().is_empty());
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
    let (app, state, test) = hooked_app(EMBEDDING_MODEL, upstream.address, "").await;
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
