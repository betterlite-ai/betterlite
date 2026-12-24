use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;

use super::call_hooks::{ASKED_STREAM, STREAM};
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, posted};

#[tokio::test]
async fn chat_success_log_stream_reaches_the_logger_once_with_the_step_call_id() {
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], STREAM);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let request = posted("/v1/chat/completions", ASKED_STREAM);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(
        exchange.body.ends_with("data: [DONE]\n\n"),
        "{}",
        exchange.body
    );
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "client-call");
}
