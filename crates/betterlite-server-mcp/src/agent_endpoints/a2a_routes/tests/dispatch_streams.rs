use std::time::Duration;

use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;

use super::support::{ANSWER, Harness, MESSAGE, PROVIDER_ONLY, agent, json, post, rpc};

#[tokio::test]
async fn dispatch_stream_relays_the_agent_events() {
    let mut harness = Harness::with_agent();
    harness.events = vec![json(ANSWER)];
    let (status, body) = harness
        .text(post(&rpc("message/stream", MESSAGE), &[]))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("data: "), "{body}");
    assert!(body.contains("hello"), "{body}");
    assert_eq!(harness.seen().opened, [json(r#""req-1""#)]);
}

#[tokio::test]
async fn dispatch_resubscribe_relays_the_agent_stream() {
    let event =
        r#"data: {"jsonrpc":"2.0","id":"req-1","result":{"kind":"status-update","taskId":"t-1"}}"#;
    let headers = [("content-type", "text/event-stream")];
    let upstream = serve(
        reply("200 OK", &headers, &format!("{event}\n\n")),
        Duration::ZERO,
    )
    .unwrap();
    let card = format!(
        r#"{{"name":"helper","url":"http://{}/a2a"}}"#,
        upstream.address
    );
    let harness = Harness::new(Some(agent(&card, "")));
    let (status, body) = harness
        .text(post(&rpc("tasks/resubscribe", r#"{"id":"t-1"}"#), &[]))
        .await;
    let forwarded = upstream.finish().unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("status-update"), "{body}");
    assert!(
        forwarded.body.contains(r#""method":"tasks/resubscribe""#),
        "{}",
        forwarded.body
    );
}

#[tokio::test]
async fn dispatch_resubscribe_without_url_answers_32000() {
    let harness = Harness::new(Some(agent(r#"{"name":"helper"}"#, PROVIDER_ONLY)));
    let (status, answer) = harness
        .answer(post(&rpc("tasks/resubscribe", "{}"), &[]))
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(answer["error"]["code"], json("-32000"));
}
