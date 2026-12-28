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

use super::{McpState, Ports};
use crate::api::mcp_rest_tools::{
    error::ToolFetchError,
    ports::{FaultTag, ListFault, ServerOutcome, ToolListPorts as _},
};
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;

#[tokio::test]
async fn empty_list_denies_access() {
    let request = Request::get("/mcp-rest/tools/list")
        .header(header::AUTHORIZATION, "Bearer sk-mcp-master")
        .body(Body::empty())
        .unwrap();
    let response = app().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("access_denied")
    );
}

fn ports() -> Ports {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-mcp-master}")
    .unwrap();
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap()
}

#[rstest]
#[case(401, FaultTag::AuthRequired)]
#[case(403, FaultTag::Forbidden)]
#[tokio::test]
async fn upstream_auth_fault(#[case] status: u16, #[case] tag: FaultTag) {
    let ports = ports();
    let error = ToolFetchError::UpstreamAuth(UpstreamAuthError {
        status_code: status,
        server_name: "test".to_owned(),
        www_authenticate: None,
    });
    let fault = ports.classify_list_failure(&error);
    assert_eq!(
        fault,
        ListFault {
            tag,
            status_code: Some(status)
        }
    );
    let outcome = ports.outcome_wire_value(&ServerOutcome::Fault(fault));
    assert_eq!(outcome.status, tag.as_str());
    assert_eq!(outcome.http_status, Some(status));
}

#[rstest]
#[case(FaultTag::AuthRequired, None, 401)]
#[case(FaultTag::AuthRequired, Some(0), 401)]
#[case(FaultTag::AuthRequired, Some(407), 407)]
#[case(FaultTag::Forbidden, None, 403)]
#[case(FaultTag::Timeout, None, 504)]
#[case(FaultTag::Unreachable, None, 502)]
#[case(FaultTag::UpstreamError, Some(429), 502)]
#[case(FaultTag::Internal, None, 500)]
#[tokio::test]
async fn fault_status(
    #[case] tag: FaultTag,
    #[case] status_code: Option<u16>,
    #[case] expected: u16,
) {
    assert_eq!(
        ports().list_fault_http_status(&ListFault { tag, status_code }),
        expected
    );
}

#[tokio::test]
async fn virtual_catalog() {
    let ports = ports();
    let definitions = ports.virtual_tool_definitions();
    assert_eq!(definitions.len(), 4);
    assert!(definitions.iter().all(|tool| !tool.input_schema.is_empty()));
    let outcome = ports.outcome_wire_value(&ServerOutcome::Ok { tool_count: 4 });
    assert_eq!(outcome.tool_count, Some(4));
    assert_eq!(outcome.status, "ok");
}
