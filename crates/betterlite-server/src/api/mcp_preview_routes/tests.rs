#![cfg(test)]

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::mcp_env_values::StdioPolicy;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::mcp_preview::{Cancelled, ErrorResponse, Outcome, PreviewRequest};
use betterlite_mcp::openapi_tools::document::OpenApiDocument;
use betterlite_mcp::openapi_tools::error::OpenApiError;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_prompts::arguments::json::Json;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::collections::BTreeSet;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::runner::{Operation, Reply, Runner};
use super::{PreviewState, router};
use crate::mcp::preview_staging::openapi::SpecLoader;

struct FakeRunner {
    calls: Mutex<Vec<(Operation, PreviewRequest)>>,
    fail: bool,
    registry: SharedRegistry,
}
impl Runner for FakeRunner {
    fn run(
        &self,
        request: PreviewRequest,
        operation: Operation,
    ) -> impl Future<Output = Result<Outcome<Reply>, Cancelled>> {
        if request.server.server_name.as_deref() == Some("test-cancel") {
            return ready(Err(Cancelled));
        }
        self.calls.lock().unwrap().push((operation, request));
        ready(Ok(if self.fail {
            Outcome::Error(ErrorResponse::from("the server is unreachable".to_owned()))
        } else {
            Outcome::Success(Reply::Connected { status: "ok" })
        }))
    }
}
struct FakeSpec;
impl SpecLoader for FakeSpec {
    fn load(&self, location: &str) -> impl Future<Output = Result<OpenApiDocument, OpenApiError>> {
        if location == "test-missing" {
            return ready(Err(OpenApiError::SpecNotFound {
                location: location.to_owned(),
            }));
        }
        assert_eq!(location, "test-spec");
        ready(Ok(serde_json::from_str(
            r#"{"paths":{"/test":{"get":{}}}}"#,
        )
        .unwrap()))
    }
}

fn app(role: Option<&str>, fail: bool) -> (Router, Arc<FakeRunner>) {
    let registry = ServerRegistry::new(RegistrySettings { public_mcp_servers: Vec::new(), public_hub_strict: false, internal_ip_ranges: None }, Vec::new(), vec![serde_json::from_str(r#"{"server_id":"test-saved","name":"test-server","transport":"http","url":"https://test-host","authentication_token":"test-secret"}"#).unwrap()]);
    let shared = Arc::new(RwLock::new(registry));
    let runner = Arc::new(FakeRunner {
        calls: Mutex::new(Vec::new()),
        fail,
        registry: Arc::clone(&shared),
    });
    let state = PreviewState {
        registry: shared,
        runner: Arc::clone(&runner),
        specs: Arc::new(FakeSpec),
        stdio: StdioPolicy {
            enabled: false,
            allowed_commands: BTreeSet::new(),
        },
    };
    let JsonData::Object(fields) = serde_json::from_str(&format!(
        r#"{{"user_role":{}}}"#,
        serde_json::to_string(&role).unwrap()
    ))
    .unwrap() else {
        panic!("auth object");
    };
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let mut context = master_caller();
    context.principal.source_key = SourceKey(Some(auth));
    (router(state).layer(Extension(context)), runner)
}

async fn call(app: Router, path: &str, body: &str) -> (StatusCode, Json) {
    let request = Request::post(path)
        .header("content-type", "application/json")
        .header("x-litellm-api-key", "test-proxy")
        .header("authorization", "Bearer test-upstream")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = timeout(Duration::from_secs(2), app.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 100_000).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[rstest]
#[case::viewer(Some("proxy_admin_viewer"))]
#[case::org(Some("org_admin"))]
#[case::internal(Some("internal_user"))]
#[case::internal_viewer(Some("internal_user_viewer"))]
#[case::team(Some("team"))]
#[case::customer(Some("customer"))]
#[case::missing(None)]
#[tokio::test]
async fn only_full_admin(#[case] role: Option<&str>) {
    let (connection, runner) = app(role, false);
    let _locked_registry = runner.registry.write().await;
    let (status, body) = call(connection, "/mcp-rest/test/connection", "{}").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, serde_json::from_str::<Json>(r#"{"detail":{"error":"User does not have permission to test MCP server connections. Only PROXY_ADMIN users can perform this action."}}"#).unwrap());
    assert!(runner.calls.lock().unwrap().is_empty());
    let (tools, tools_runner) = app(role, false);
    let _tools_locked = tools_runner.registry.write().await;
    let (tool_status, tool_body) = call(tools, "/mcp-rest/test/tools/list", "{}").await;
    assert_eq!(tool_status, StatusCode::FORBIDDEN);
    assert_eq!(tool_body, serde_json::from_str::<Json>(r#"{"detail":{"error":"User does not have permission to test MCP server tools. Only PROXY_ADMIN users can perform this action."}}"#).unwrap());
    assert!(tools_runner.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::connection("/mcp-rest/test/connection", Operation::Connection)]
#[case::tools("/mcp-rest/test/tools/list", Operation::Tools)]
#[tokio::test]
async fn stages_before_runner(#[case] path: &str, #[case] operation: Operation) {
    let (service, runner) = app(Some("proxy_admin"), false);
    let (status, body) = call(service, path, r#"{"server_id":"test-saved","transport":"http","auth_type":"oauth2","url":"https://test-host"}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        serde_json::from_str::<Json>(r#"{"status":"ok"}"#).unwrap()
    );
    let mut calls = runner.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let (seen_operation, request) = calls.pop().unwrap();
    drop(calls);
    assert_eq!(seen_operation, operation);
    assert!(request.server.credentials.is_some());
    assert_eq!(
        request.oauth2_headers["Authorization"].expose_secret(),
        "Bearer test-upstream"
    );
    assert_eq!(
        request.raw_headers["x-litellm-api-key"].expose_secret(),
        "test-proxy"
    );
    assert_eq!(
        serde_json::to_string(&request.server.mcp_info).unwrap(),
        r#"{"protocol_version":"auto"}"#
    );
}

#[rstest]
#[case::connection("/mcp-rest/test/connection")]
#[case::tools("/mcp-rest/test/tools/list")]
#[tokio::test]
async fn runner_errors_are_data(#[case] path: &str) {
    let (service, runner) = app(Some("proxy_admin"), true);
    let (status, body) = call(service, path, r#"{"url":"https://test-host"}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        serde_json::from_str::<Json>(
            r#"{"status":"error","error":true,"message":"the server is unreachable"}"#
        )
        .unwrap()
    );
    assert_eq!(runner.calls.lock().unwrap().len(), 1);
}

#[rstest]
#[case::loaded("test-spec", "Found 1 tools from OpenAPI spec")]
#[case::missing(
    "test-missing",
    "Failed to load OpenAPI spec: OpenAPI spec not found at test-missing"
)]
#[tokio::test]
async fn spec_does_not_create_client(#[case] location: &str, #[case] message: &str) {
    let (service, runner) = app(Some("proxy_admin"), false);
    let (status, body) = call(
        service,
        "/mcp-rest/test/tools/list",
        &format!(r#"{{"spec_path":"{location}","server_id":"test-saved"}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(serde_json::to_string(&body).unwrap().contains(message));
    assert!(runner.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::connection("/mcp-rest/test/connection")]
#[case::tools("/mcp-rest/test/tools/list")]
#[tokio::test]
async fn validation_shape(#[case] path: &str) {
    let (service, runner) = app(Some("proxy_admin"), false);
    let (status, body) = call(service, path, r#"{"transport":"http"}"#).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body, serde_json::from_str::<Json>(r#"{"detail":[{"type":"value_error","loc":["body"],"msg":"Value error, url or spec_path is required for HTTP/SSE transport","input":{"transport":"http"}}]}"#).unwrap());
    assert!(runner.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancelled_runner_finishes_request() {
    let (service, _runner) = app(Some("proxy_admin"), false);
    let request = Request::post("/mcp-rest/test/connection")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"server_name":"test-cancel","url":"https://test-host"}"#,
        ))
        .unwrap();
    assert_eq!(
        service.oneshot(request).await.unwrap().status(),
        StatusCode::REQUEST_TIMEOUT
    );
}

#[rstest]
#[case::shape(r#"{"args":42}"#, "invalid type")]
#[case::stdio(
    r#"{"transport":"stdio","command":"test-command","args":["test"]}"#,
    "Value error,"
)]
#[tokio::test]
async fn rejects_shape_and_stdio(#[case] input: &str, #[case] message: &str) {
    let (service, runner) = app(Some("proxy_admin"), false);
    let (status, body) = call(service, "/mcp-rest/test/connection", input).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let encoded = serde_json::to_string(&body).unwrap();
    assert!(encoded.contains(r#""loc":["body"]"#));
    assert!(encoded.contains(r#""type":"value_error""#));
    assert!(encoded.contains(message));
    assert!(runner.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::connection("/mcp-rest/test/connection", "test-spec")]
#[case::empty_tools("/mcp-rest/test/tools/list", "")]
#[tokio::test]
async fn spec_branch_is_tools_only(#[case] path: &str, #[case] spec: &str) {
    let (service, runner) = app(Some("proxy_admin"), false);
    let (status, _) = call(
        service,
        path,
        &format!(r#"{{"spec_path":"{spec}","url":"https://test-host"}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(runner.calls.lock().unwrap().len(), 1);
}

#[rstest]
#[case::v1("/v1/mcp-rest/test/connection")]
#[case::openai("/openai/v1/mcp-rest/test/connection")]
#[tokio::test]
async fn no_route_aliases(#[case] path: &str) {
    let (service, _runner) = app(Some("proxy_admin"), false);
    let request = Request::post(path).body(Body::empty()).unwrap();
    assert_eq!(
        service.oneshot(request).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
}
