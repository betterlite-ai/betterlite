use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::{Method, StatusCode};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::support::{
    CALL_ID, DispatchReply, Harness, config, harness, hidden, messages_body, request, send,
};
use crate::api::anthropic_messages_routes::handler::MESSAGES_PATH;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::router;
use crate::routes::tests::state_for;

const MESSAGE: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-3-haiku-20240307","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":1}}"#;

async fn posted(harness: &Harness) -> StatusCode {
    let answer = send(
        &harness.router(),
        request(
            Method::POST,
            MESSAGES_PATH,
            Some(&messages_body(None)),
            true,
        ),
    )
    .await;
    drain_tasks(&harness.server).await;
    answer.status
}

#[tokio::test]
async fn messages_success_log_a_full_reply_reaches_the_logger_once_with_the_call_id() {
    let body: JsonMap = serde_json::from_str(MESSAGE).unwrap();
    let harness = harness(DispatchReply::Message {
        body,
        hidden: hidden(),
    });
    assert_eq!(posted(&harness).await, StatusCode::OK);
    let logged = harness.seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, CALL_ID);
    assert_eq!(logged[0].upstream, None);
}

#[tokio::test]
async fn messages_success_log_a_failed_call_logs_no_success() {
    let harness = harness(DispatchReply::Ordinary {
        status: Some(503),
        message: "unavailable",
        timeout: None,
    });
    assert_eq!(posted(&harness).await, StatusCode::SERVICE_UNAVAILABLE);
    assert!(harness.seen.logged().is_empty());
}

#[tokio::test]
async fn messages_success_log_a_native_anthropic_reply_carries_its_upstream_exchange() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], MESSAGE),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&config(&format!(
        "general_settings:\n  master_key: sk-route-test\nmodel_list:\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n      api_base: {api_base}\n      api_key: sk-upstream\n"
    )));
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    let asked = messages_body(None);
    let answer = send(
        &application,
        request(Method::POST, MESSAGES_PATH, Some(&asked), true),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
    let _sent = upstream.finish().unwrap();
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    let call_id = answer.headers["x-litellm-call-id"].to_str().unwrap();
    assert_eq!(logged[0].call_id, call_id);
    assert_eq!(
        logged[0].upstream,
        Some((format!("{api_base}/v1/messages"), 200_u16))
    );
}
