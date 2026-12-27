#![cfg(test)]

use std::time::Duration;

use axum::http::StatusCode;
use betterlite_error::openai::body::OpenaiErrorBody;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use serde::Deserialize;

use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, posted};

#[derive(Deserialize)]
struct ErrorReply {
    error: OpenaiErrorBody,
}

#[tokio::test]
async fn masks_private_details_in_provider_type_and_param() {
    let answer = reply(
        "400 Bad Request",
        &[("content-type", "application/json")],
        r#"{"error":{"message":"bad input","type":"invalid at 10.0.0.1","param":"messages /home/private/file"}}"#,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let request = posted(
        "/v1/chat/completions",
        r#"{"model":"routed","messages":[]}"#,
    );
    let exchange = exchanged(app, request, upstream).await;
    drain_tasks(&state).await;
    assert_eq!(exchange.status, StatusCode::BAD_REQUEST);
    let ErrorReply { error } = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(error.kind.as_deref(), Some("invalid at REDACTED"));
    assert_eq!(error.param.as_deref(), Some("messages REDACTED"));
    assert_eq!(error.code.as_deref(), Some("400"));
}
