use axum::Router;
use axum::http::{Method, StatusCode};

use super::support::*;
use crate::api::anthropic_messages_routes::handler::{GATEWAY_PATH, MESSAGES_PATH};
use crate::routes::tests::router as application;
use crate::routes::tests::state_for;

fn normal_reply() -> DispatchReply {
    DispatchReply::Message {
        body: message_body("gpt-4o"),
        hidden: hidden(),
    }
}

async fn method_not_allowed(router: &Router, path: &str, harness: &Harness) -> Answer {
    let answer = send(router, request(Method::GET, path, None, true)).await;
    assert_eq!(answer.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(answer.json()["detail"], "Method Not Allowed");
    assert_eq!(answer.headers["allow"], "POST");
    assert_eq!(answer.json().get("error"), None);
    assert!(harness.dispatch.calls().is_empty());
    answer
}

#[tokio::test]
async fn methods_and_paths() {
    let harness = harness(normal_reply());
    let router = harness.router();
    method_not_allowed(&router, MESSAGES_PATH, &harness).await;
    method_not_allowed(&router, GATEWAY_PATH, &harness).await;

    let direct = send(
        &router,
        request(
            Method::POST,
            MESSAGES_PATH,
            Some(&messages_body(None)),
            true,
        ),
    )
    .await;
    let gateway = send(
        &router,
        request(Method::POST, GATEWAY_PATH, Some(&messages_body(None)), true),
    )
    .await;
    assert_eq!(direct.status, StatusCode::OK);
    assert_eq!(gateway.status, StatusCode::OK);
    assert_eq!(direct.headers["x-litellm-call-id"], CALL_ID);
    assert_eq!(gateway.headers["x-litellm-call-id"], CALL_ID);
    assert_eq!(direct.json()["model"], "messages-test");
    assert_eq!(gateway.json()["model"], "messages-test");
    let calls = harness.dispatch.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
    assert_eq!(
        calls[0]
            .get("litellm_call_id")
            .and_then(|value| value.as_str()),
        Some(CALL_ID)
    );
}

#[tokio::test]
async fn query_parameters_are_not_read() {
    let harness = harness(normal_reply());
    let router = harness.router();
    let plain = send(
        &router,
        request(
            Method::POST,
            MESSAGES_PATH,
            Some(&messages_body(None)),
            true,
        ),
    )
    .await;
    let queried = send(
        &router,
        request(
            Method::POST,
            "/v1/messages?foo=bar",
            Some(&messages_body(None)),
            true,
        ),
    )
    .await;
    assert_eq!(plain.status, StatusCode::OK);
    assert_eq!(queried.status, StatusCode::OK);
    let calls = harness.dispatch.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
    assert!(!calls[1].contains_key("foo"));
}

#[tokio::test]
async fn messages_is_not_an_alias() {
    let state = state_for(&auth_config());
    let router = application(state, Router::new(), Router::new());
    let answer = send(
        &router,
        request(Method::POST, "/messages", Some(&messages_body(None)), false),
    )
    .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.json()["detail"], "Not Found");
}

// the call gets the pre-call step's own state, the one _complete_xai's failure post lands on
#[tokio::test]
async fn messages_route_hands_its_state_to_the_dispatch() {
    let harness = harness(normal_reply());
    let router = harness.router();
    let body = messages_body(None);
    let answer = send(
        &router,
        request(Method::POST, MESSAGES_PATH, Some(&body), true),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(harness.dispatch.states(), vec![Some(CALL_ID.to_owned())]);
}
