use std::time::Duration;

use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_server_management::pre_call::failure::PreCallFailure;
use rstest::rstest;

use super::support::{Harness, MESSAGE, PROXY_URL, SendReply, agent, json, post, rpc};

const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];

#[tokio::test]
async fn dispatch_send_reaches_the_agent_and_the_success_hook() {
    let harness = Harness::with_agent();
    let (status, answer) = harness
        .answer(post(&rpc("message/send", MESSAGE), &[]))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["result"]["parts"][0]["text"], json(r#""hello""#));
    let seen = harness.seen();
    let sent = &seen.sends[0];
    assert_eq!(sent.request_id, json(r#""req-1""#));
    assert_eq!(sent.model, "a2a_agent/helper");
    assert_eq!(sent.api_base.as_deref(), Some("http://agent.test/a2a"));
    assert_eq!(sent.metadata["agent_id"], json(r#""agent-1""#));
    assert!(sent.deferred);
    assert_eq!(seen.successes.len(), 1);
    assert_eq!(seen.enqueued, 1);
}

#[tokio::test]
async fn dispatch_send_without_an_id_sends_an_empty_id() {
    let harness = Harness::with_agent();
    let body = format!(r#"{{"jsonrpc":"2.0","method":"message/send","params":{MESSAGE}}}"#);
    let (status, _answer) = harness.answer(post(&body, &[])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(harness.seen().sends[0].request_id, json(r#""""#));
}

#[tokio::test]
async fn dispatch_send_with_bad_params_answers_32602() {
    let harness = Harness::with_agent();
    let (status, answer) = harness
        .answer(post(&rpc("message/send", r#"{"message":5}"#), &[]))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(answer["error"]["code"], json("-32602"));
    let message = answer["error"]["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("Invalid params: "), "{message}");
    assert!(harness.seen().sends.is_empty());
}

#[tokio::test]
async fn dispatch_unknown_method_answers_32601() {
    let harness = Harness::with_agent();
    let (status, answer) = harness.answer(post(&rpc("tasks/bogus", "{}"), &[])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let expected = r#"{"jsonrpc":"2.0","id":"req-1","error":{"code":-32601,"message":"Method 'tasks/bogus' not found"}}"#;
    assert_eq!(answer, json(expected));
}

#[rstest]
#[case::bad_request(SendReply::BadRequest, StatusCode::BAD_REQUEST, -32_602, "bad message")]
#[case::other(SendReply::Failed, StatusCode::INTERNAL_SERVER_ERROR, -32_603, "Internal error: agent down")]
#[tokio::test]
async fn dispatch_failed_send_runs_the_failure_hook_once(
    #[case] reply: SendReply,
    #[case] expected_status: StatusCode,
    #[case] code: i64,
    #[case] message: &str,
) {
    let mut harness = Harness::with_agent();
    harness.reply = reply;
    let (status, answer) = harness
        .answer(post(&rpc("message/send", MESSAGE), &[]))
        .await;
    assert_eq!(status, expected_status);
    let expected = format!(
        r#"{{"jsonrpc":"2.0","id":"req-1","error":{{"code":{code},"message":"{message}"}}}}"#
    );
    assert_eq!(answer, json(&expected));
    let seen = harness.seen();
    assert_eq!(seen.failures.len(), 1);
    assert_eq!(seen.enqueued, 0);
}

#[tokio::test]
async fn dispatch_invalid_json_answers_32603_with_500() {
    let harness = Harness::with_agent();
    let (status, answer) = harness.answer(post("{not json", &[])).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(answer["id"], json("null"));
    assert_eq!(answer["error"]["code"], json("-32603"));
    let message = answer["error"]["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("Internal error: "), "{message}");
    assert_eq!(harness.seen().failures.len(), 1);
}

#[tokio::test]
async fn dispatch_pre_call_http_failure_passes_through() {
    let mut harness = Harness::with_agent();
    harness.pre_call_failure = Some(PreCallFailure::Http {
        status: 403,
        detail: json(r#""blocked""#),
    });
    let (status, answer) = harness
        .answer(post(&rpc("message/send", MESSAGE), &[]))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(answer, json(r#"{"detail":"blocked"}"#));
    assert!(harness.seen().failures.is_empty());
}

#[rstest]
#[case::params_not_object("[1]", "params must be an object")]
#[case::config_not_object(
    r#"{"pushNotificationConfig":5}"#,
    "pushNotificationConfig must be an object"
)]
#[case::url_not_text(r#"{"url":5}"#, "Push notification URL must be a string")]
#[case::plain_http(
    r#"{"pushNotificationConfig":{"url":"http://hook.test"}}"#,
    "Push notification URL must use HTTPS"
)]
#[tokio::test]
async fn dispatch_push_config_checks_answer_400(#[case] params: &str, #[case] detail: &str) {
    let harness = Harness::with_agent();
    let body = rpc("tasks/pushNotificationConfig/set", params);
    let (status, answer) = harness.answer(post(&body, &[])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(answer["detail"], json(&format!("\"{detail}\"")));
    assert!(harness.seen().failures.is_empty());
}

#[tokio::test]
async fn dispatch_task_methods_go_to_the_agent() {
    let answer_text = r#"{"jsonrpc":"2.0","id":"req-1","result":{"id":"t-1","kind":"task","contextId":"c-1","status":{"state":"completed"}}}"#;
    let upstream = serve(reply("200 OK", &JSON_HEADERS, answer_text), Duration::ZERO).unwrap();
    let card = format!(
        r#"{{"name":"helper","url":"http://{}/a2a"}}"#,
        upstream.address
    );
    let harness = Harness::new(Some(agent(&card, "")));
    let (status, answer) = harness
        .answer(post(&rpc("tasks/get", r#"{"id":"t-1"}"#), &[]))
        .await;
    let forwarded = upstream.finish().unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["result"]["id"], json(r#""t-1""#));
    assert!(
        forwarded.body.contains(r#""method":"tasks/get""#),
        "{}",
        forwarded.body
    );
    assert_eq!(harness.seen().successes.len(), 1);
}

#[tokio::test]
async fn dispatch_extended_card_points_at_the_proxy() {
    let answer_text = r#"{"jsonrpc":"2.0","id":"req-1","result":{"name":"helper","url":"http://internal/a2a","protocolVersion":"0.3"}}"#;
    let upstream = serve(reply("200 OK", &JSON_HEADERS, answer_text), Duration::ZERO).unwrap();
    let card = format!(
        r#"{{"name":"helper","url":"http://{}/a2a"}}"#,
        upstream.address
    );
    let harness = Harness::new(Some(agent(&card, "")));
    let body = rpc("agent/getAuthenticatedExtendedCard", "{}");
    let (status, answer) = harness.answer(post(&body, &[])).await;
    upstream.finish().unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["result"]["url"], json(&format!("\"{PROXY_URL}\"")));
}
