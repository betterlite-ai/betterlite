#![cfg(test)]

use crate::routes::tests::{router, state_for};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use betterlite_config::loader::ConfigLoader;
use rstest::rstest;
use std::collections::BTreeMap;
use tower::ServiceExt as _;

fn app() -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-mcp-master}")
    .unwrap();
    router(state_for(&config), Router::new(), Router::new())
}

#[rstest]
#[case::list("GET", "/mcp-rest/tools/list")]
#[case::call("POST", "/mcp-rest/tools/call")]
#[case::preview("POST", "/mcp-rest/test/connection")]
#[case::preview_tools("POST", "/mcp-rest/test/tools/list")]
#[tokio::test]
async fn requires_key(#[case] method: &str, #[case] path: &str) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app().oneshot(request).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn unknown_server_is_rejected() {
    let request = Request::post("/mcp-rest/tools/call")
        .header(header::AUTHORIZATION, "Bearer sk-mcp-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"server_id":"missing","name":"missing-tool","arguments":{}}"#,
        ))
        .unwrap();
    let response = app().oneshot(request).await.unwrap();
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("server_not_found")
    );
}
