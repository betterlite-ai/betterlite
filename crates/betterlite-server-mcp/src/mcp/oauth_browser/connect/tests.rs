#![cfg(test)]

use axum::http::StatusCode;

use crate::mcp::oauth_browser::tests::support::{
    TestBrowser, get_request, header_text, json, post_form, post_json, response_json, send,
};

const UNKNOWN_FLOW: &str =
    r#"{"error":"invalid_request","error_description":"unknown or expired connect flow"}"#;

#[tokio::test]
async fn the_describe_route_requires_a_flow_handle() {
    let response = send(
        TestBrowser::default().router(),
        get_request("/authorize/flow"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"detail":[{"type":"missing","loc":["query","flow"],"msg":"Field required","input":null}]}"#
        )
    );
}

#[tokio::test]
async fn an_unknown_flow_handle_answers_400_invalid_request() {
    let response = send(
        TestBrowser::default().router(),
        get_request("/authorize/flow?flow=abc"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(header_text(&response, "cache-control"), "no-store");
    assert_eq!(response_json(response).await, json(UNKNOWN_FLOW));
}

#[tokio::test]
async fn the_complete_route_requires_the_form_flow_field() {
    let response = send(
        TestBrowser::default().router(),
        post_form("/authorize/complete", ""),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"detail":[{"type":"missing","loc":["body","flow"],"msg":"Field required","input":null}]}"#
        )
    );
}

#[tokio::test]
async fn an_unknown_flow_handle_on_complete_answers_400() {
    let response = send(
        TestBrowser::default().router(),
        post_form("/authorize/complete", "flow=abc&decision=approve"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response_json(response).await, json(UNKNOWN_FLOW));
}

#[tokio::test]
async fn a_json_body_on_complete_is_not_a_form_and_has_no_flow() {
    let response = send(
        TestBrowser::default().router(),
        post_json("/authorize/complete", r#"{"flow":"abc"}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"detail":[{"type":"missing","loc":["body","flow"],"msg":"Field required","input":null}]}"#
        )
    );
}
