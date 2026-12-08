use axum::http::StatusCode;

use super::support::{
    Harness, MEMBER, PLAIN_SERVER, byok_uri, call, capture, context, oauth_uri, post,
};

#[tokio::test]
async fn no_response_or_log_line_carries_a_submitted_secret() {
    let (captured, guard) = capture();
    let harness = Harness::new().for_server(PLAIN_SERVER);
    harness.store().fail_store();
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"sk-live-access","refresh_token":"sk-live-refresh"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    drop(guard);
    assert!(!reply.text().contains("sk-live-access"));
    assert!(!reply.text().contains("sk-live-refresh"));
    let logs = captured.text();
    assert!(logs.contains("the MCP user credential request failed"));
    assert!(logs.contains("the per-user MCP credential could not be read or written"));
    assert!(!logs.contains("sk-live-access"));
    assert!(!logs.contains("sk-live-refresh"));
}

#[tokio::test]
async fn a_validation_error_does_not_echo_the_rejected_input() {
    let reply = call(
        Harness::new().router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":"sk-hidden","save":"no"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!reply.text().contains("sk-hidden"));
    assert!(!reply.text().contains("\"input\""));
}
