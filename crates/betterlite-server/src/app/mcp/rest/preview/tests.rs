#![cfg(test)]

use std::collections::BTreeMap;

use super::PreviewFactory;
use crate::api::mcp_preview_routes::runner::ClientFactory as _;
use crate::app::mcp::state::McpState;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_mcp::mcp_preview::{PreviewRequest, prepare::prepare_client};
use rstest::rstest;
use secrecy::SecretString;
use std::sync::Arc;
use tower::ServiceExt as _;

use crate::routes::tests::{router, state_for};

fn application() -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-mcp-master}")
    .unwrap();
    router(state_for(&config), Router::new(), Router::new())
}

#[rstest]
#[case::connection("/mcp-rest/test/connection")]
#[case::tools("/mcp-rest/test/tools/list")]
#[tokio::test]
async fn key_before_validation(
    #[case] path: &str,
    #[values(None, Some("Bearer sk-invalid"))] key: Option<&str>,
) {
    let mut request = Request::post(path).header(header::CONTENT_TYPE, "application/json");
    if let Some(value) = key {
        request = request.header(header::AUTHORIZATION, value);
    }
    let response = application()
        .oneshot(request.body(Body::from("{}")).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[rstest]
#[case::connection(
    "/mcp-rest/test/connection",
    r#"{"transport":"http"}"#,
    StatusCode::UNPROCESSABLE_ENTITY,
    "url or spec_path is required"
)]
#[case::tools(
    "/mcp-rest/test/tools/list",
    r#"{"transport":"http"}"#,
    StatusCode::UNPROCESSABLE_ENTITY,
    "url or spec_path is required"
)]
#[case::spec(
    "/mcp-rest/test/tools/list",
    r#"{"transport":"http","spec_path":"missing-mcp-8626.json"}"#,
    StatusCode::OK,
    "Failed to load OpenAPI spec"
)]
#[case::unreachable(
    "/mcp-rest/test/connection",
    r#"{"transport":"http","url":"http://127.0.0.1:1/mcp"}"#,
    StatusCode::OK,
    "the server is unreachable"
)]
#[case::unavailable_tools(
    "/mcp-rest/test/tools/list",
    r#"{"transport":"http","url":"http://127.0.0.1:1/mcp"}"#,
    StatusCode::OK,
    "the server is unreachable"
)]
#[tokio::test]
async fn authenticated_preview(
    #[case] path: &str,
    #[case] input: &'static str,
    #[case] expected: StatusCode,
    #[case] message: &str,
) {
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer sk-mcp-master")
        .body(Body::from(input))
        .unwrap();
    let response = application().oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let body = std::str::from_utf8(&bytes).unwrap();
    assert!(body.contains(message), "{body}");
}

#[tokio::test]
async fn preview_uses_presented_token() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("")
    .unwrap();
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let factory = PreviewFactory {
        upstream: Arc::clone(mcp.upstream.as_ref().unwrap()),
        registry: Arc::clone(&mcp.core.registry),
    };
    let request = prepare_client(PreviewRequest {
        server: serde_json::from_str(r#"{"auth_type":"oauth2","server_id":"saved","url":"https://mcp.test","oauth2_flow":"authorization_code"}"#).unwrap(),
        mcp_auth_header: None,
        oauth2_headers: BTreeMap::from([("Authorization".to_owned(), SecretString::from("Bearer preview-only"))]),
        raw_headers: BTreeMap::new(),
    }).unwrap();
    let client = factory.create(request).await.unwrap();
    let auth = client.auth.prepare_request_auth().unwrap();
    assert_eq!(
        auth.headers.get("Authorization").unwrap(),
        "Bearer preview-only"
    );
}
