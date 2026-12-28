#![cfg(test)]

use std::collections::BTreeMap;

use super::{PreviewFactory, SharedServices};
use crate::api::mcp_preview_routes::runner::ClientFactory as _;
use crate::app::mcp::state::McpState;
use crate::auth::route_match::admit;
use crate::routes::tests::empty_config;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http::mcp_sigv4::McpSigV4Settings;
use betterlite_mcp::client::sessions::negotiate::ClientCapabilities;
use betterlite_mcp::mcp_preview::{PreviewRequest, prepare::prepare_client};
use betterlite_mcp::request_context::legacy_callbacks::CallerCapture;
use betterlite_server_mcp::mcp::upstream_client::ports::{AwsSigner as _, CallbackFactory as _};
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
    r#"{"transport":"http","client_secret":"preview-only"}"#,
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
    if expected == StatusCode::UNPROCESSABLE_ENTITY {
        let error: JsonValue = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(error["detail"][0]["type"], "value_error");
        assert_eq!(error["detail"][0]["loc"], serde_json::json!(["body"]));
        assert!(error["detail"][0].get("input").is_none());
        assert!(!body.contains("preview-only"));
    }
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

#[test]
fn preview_admission_is_exact() {
    admit("/mcp-rest/test/connection", "POST").unwrap();
    admit("/mcp-rest/test/tools/list", "POST").unwrap();
    admit("/mcp-rest/test/tools/delete", "POST").unwrap_err();
    admit("/mcp-rest/test/connection", "GET").unwrap_err();
}

#[tokio::test]
async fn preview_shares_client_services() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let services = SharedServices(Arc::clone(&mcp.upstream.as_ref().unwrap().clients));
    let handlers = services.handlers(
        CallerCapture {
            user_api_key_auth: None,
            raw_headers: None,
            client_ip: None,
        },
        ClientCapabilities {
            sampling: true,
            elicitation: true,
        },
    );
    assert!(handlers.sampling.is_some());
    assert!(handlers.elicitation.is_some());
    let signer = services
        .signer(McpSigV4Settings {
            aws_access_key_id: Some(SecretString::from("preview")),
            aws_secret_access_key: Some(SecretString::from("example")),
            aws_session_token: None,
            aws_region_name: Some("eu-west-2".to_owned()),
            aws_service_name: Some("execute-api".to_owned()),
            aws_role_name: None,
            aws_session_name: None,
        })
        .await
        .unwrap();
    assert_eq!(signer.service_name, "execute-api");
    assert_eq!(signer.region_name, "eu-west-2");
}
