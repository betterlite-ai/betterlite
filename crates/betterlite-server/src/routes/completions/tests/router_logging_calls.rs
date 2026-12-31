use std::time::Duration;

use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;

use super::{ANSWER, STREAM};
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, posted};
use crate::routes::embeddings::tests::router_logging_calls::Endpoint;

const TEXT: Endpoint = Endpoint {
    model: "text-completion-openai/gpt-3.5-turbo-instruct",
    path: "/v1/completions",
    request: r#"{"model":"routed","prompt":"hi"}"#,
    answer: ANSWER,
};

#[tokio::test]
async fn router_added_after_startup() {
    TEXT.added().await;
}

#[tokio::test]
async fn router_retries_provider() {
    TEXT.retry().await;
}

#[tokio::test]
async fn router_logging_deployments() {
    TEXT.logging().await;
}

#[tokio::test]
async fn router_logging_cooldown() {
    TEXT.cooled(false).await;
}

#[tokio::test]
async fn router_streams_text() {
    let headers = [("content-type", "text/event-stream")];
    let upstream = serve(reply("200 OK", &headers, STREAM), Duration::ZERO).unwrap();
    let (app, state, _) = hooked_app(
        TEXT.model,
        upstream.address,
        "    model_info: {id: streaming}",
    )
    .await;
    let request = posted(
        TEXT.path,
        r#"{"model":"routed","prompt":"hi","stream":true}"#,
    );
    let response = exchanged(app, request, upstream).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.headers["x-litellm-model-id"], "streaming");
    assert!(response.body.contains(" hello"));
    assert!(response.body.contains(" there"));
    assert!(response.body.ends_with("data: [DONE]\n\n"));
    drain_tasks(&state).await;
}
