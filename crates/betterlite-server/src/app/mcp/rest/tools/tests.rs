#![cfg(test)]

use std::collections::BTreeMap;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use betterlite_config::{loader::ConfigLoader, sections::settings::JsonValue};
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::{
    app::tests::master_key_config,
    routes::tests::{router, state_for},
    state::ServerState,
};

async fn send(request: Request<Body>) -> Response {
    let state = state_for(&master_key_config());
    router(state, Router::new(), Router::new())
        .oneshot(request)
        .await
        .unwrap()
}

async fn json_body(response: Response) -> JsonValue {
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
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
    assert_eq!(send(request).await.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn unknown_server_is_rejected() {
    let request = Request::post("/mcp-rest/tools/call")
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"server_id":"missing","name":"missing-tool","arguments":{}}"#,
        ))
        .unwrap();
    let response = send(request).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = json_body(response).await;
    assert_eq!(body["detail"]["error"], "server_not_found");
}

use betterlite_mcp::wire_compat::errors::UpstreamAuthError;

use super::{McpState, Ports};
use crate::api::mcp_rest_tools::{
    error::ToolFetchError,
    ports::{FaultTag, ListFault, ServerOutcome, ToolListPorts as _},
};

#[rstest]
#[case::empty("/mcp-rest/tools/list", StatusCode::OK, "unexpected_error")]
#[case::named(
    "/mcp-rest/tools/list?server_id=missing",
    StatusCode::FORBIDDEN,
    "access_denied"
)]
#[tokio::test]
async fn list_access_denial(#[case] path: &str, #[case] status: StatusCode, #[case] message: &str) {
    let request = Request::get(path)
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let response = send(request).await;
    assert_eq!(response.status(), status);
    let result = json_body(response).await;
    if status == StatusCode::OK {
        assert_eq!(result["tools"], JsonValue::Array(Vec::new()));
        assert_eq!(result["error"], message);
    } else {
        assert_eq!(result["detail"]["error"], message);
    }
}

pub(super) fn configured(text: &str) -> Arc<ServerState> {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    state_for(&loader.load(text).unwrap())
}

pub(super) fn ports_for(state: &Arc<ServerState>) -> Ports {
    let mcp = McpState::shared(state);
    Ports::build(&mcp, state, mcp.upstream.as_ref().unwrap()).unwrap()
}

pub(super) fn ports() -> Ports {
    ports_for(&state_for(&master_key_config()))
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
    assert_eq!(fault.tag, tag);
    assert_eq!(fault.status_code, Some(status));
    let outcome = ports.outcome_wire_value(&ServerOutcome::Fault(fault));
    assert_eq!(outcome.status, tag.as_str());
    assert_eq!(outcome.tool_count, None);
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
    assert_eq!(
        (outcome.status, outcome.tool_count, outcome.http_status),
        ("ok", Some(4), None)
    );
}

use betterlite_http::proxy::limits::TransportLimits;

use super::{
    execution::{Local, Progress},
    tool_reply,
};

#[rstest]
#[case::absent(
    r#"{"content":[{"type":"text","text":"failed"}],"isError":true}"#,
    r#"{"content":[{"type":"text","text":"failed","_meta":null,"annotations":null}],"isError":true,"_meta":null,"structuredContent":null,"resultType":"complete"}"#
)]
#[case::present(
    r#"{"content":[{"type":"text","text":"ok","_meta":{"id":"text"},"annotations":{"audience":["user"],"priority":null,"lastModified":null}}],"isError":false,"_meta":{"id":"upstream"},"structuredContent":{"ok":true}}"#,
    r#"{"content":[{"type":"text","text":"ok","_meta":{"id":"text"},"annotations":{"audience":["user"],"priority":null,"lastModified":null}}],"isError":false,"_meta":{"id":"upstream"},"structuredContent":{"ok":true},"resultType":"complete"}"#
)]
#[case::fractional_priority(
    r#"{"content":[{"type":"text","text":"ok","annotations":{"priority":0.5}}]}"#,
    r#"{"content":[{"type":"text","text":"ok","annotations":{"audience":null,"priority":0.5,"lastModified":null},"_meta":null}],"isError":false,"_meta":null,"structuredContent":null,"resultType":"complete"}"#
)]
#[case::typed_defaults(
    r#"{"content":[{"type":"audio","data":"YQ==","mimeType":"audio/wav"}],"structuredContent":{"content":[{"type":"text"}]}}"#,
    r#"{"content":[{"type":"audio","data":"YQ==","mimeType":"audio/wav","annotations":null,"_meta":null}],"structuredContent":{"content":[{"type":"text"}]},"_meta":null,"isError":false,"resultType":"complete"}"#
)]
#[case::nested_defaults(
    r#"{"content":[
        {"type":"text","text":"ok","annotations":{"audience":["user"]}},
        {"type":"image","data":"YQ==","mimeType":"image/png","annotations":{"priority":0},"custom":true},
        {"type":"resource_link","name":"a","uri":"file:///a"},
        {"type":"resource_link","name":"doc","uri":"file:///doc","icons":[{"src":"file:///icon"}],"_meta":{"id":"doc"}},
        {"type":"resource","resource":{"uri":"file:///doc","text":"body"}},
        {"type":"resource","resource":{"uri":"file:///img","blob":"YQ==","_meta":{"id":"img"}}}
    ],"isError":false}"#,
    r#"{"content":[
        {"type":"text","text":"ok","annotations":{"audience":["user"],"priority":null,"lastModified":null},"_meta":null},
        {"type":"image","data":"YQ==","mimeType":"image/png","annotations":{"audience":null,"priority":0.0,"lastModified":null},"_meta":null},
        {"type":"resource_link","name":"a","uri":"file:///a","title":null,"description":null,"mimeType":null,"size":null,"icons":null,"annotations":null,"_meta":null},
        {"type":"resource_link","name":"doc","uri":"file:///doc","title":null,"description":null,"mimeType":null,"size":null,
         "icons":[{"src":"file:///icon","mimeType":null,"sizes":null,"theme":null}],"annotations":null,"_meta":{"id":"doc"}},
        {"type":"resource","resource":{"uri":"file:///doc","text":"body","mimeType":null,"_meta":null},"annotations":null,"_meta":null},
        {"type":"resource","resource":{"uri":"file:///img","blob":"YQ==","mimeType":null,"_meta":{"id":"img"}},"annotations":null,"_meta":null}
    ],"isError":false,"structuredContent":null,"_meta":null,"resultType":"complete"}"#
)]
#[tokio::test]
async fn tool_reply_serializes_metadata(#[case] input: &'static str, #[case] expected: &str) {
    let response = tool_reply(Response::new(Body::from(input))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(expected).unwrap());
}

#[rstest]
#[case::at_limit(0_usize, StatusCode::OK)]
#[case::over_limit(1_usize, StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn local_tool_reply_limit(#[case] excess: usize, #[case] status: StatusCode) {
    use betterlite_mcp::wire_compat::{
        result_conversion::complete_call_tool_result, tool_outcome::TextResult,
    };

    use crate::api::mcp_rest_tools::reply::ToolListReply;
    let overhead = r#"{"content":[{"type":"text","text":""}],"isError":false}"#.len();
    let length = TransportLimits::DEFAULT.body_bytes.saturating_add(excess);
    let text = "x".repeat(length.saturating_sub(overhead));
    let local = ToolOutcome::Text(TextResult { text });
    let result = complete_call_tool_result(local, WireCompat::Legacy);
    let reply = ToolListReply::json(200, &result);
    assert_eq!(reply.body.len(), length);
    assert_eq!(tool_reply(reply.into_response()).await.status(), status);
}

#[rstest]
#[case::missing_resource_data(
    r#"{"content":[{"type":"resource","resource":{"uri":"file:///empty"}}]}"#
)]
#[case::non_finite_priority(
    r#"{"content":[{"type":"text","text":"ok","annotations":{"priority":1e400}}]}"#
)]
#[tokio::test]
async fn invalid_tool_result_returns_http_failure(#[case] input: &'static str) {
    let response = Response::new(Body::from(input));
    assert_eq!(
        tool_reply(response).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
}
use std::sync::Arc;

use betterlite_mcp::{
    openapi_tools::{output::OpenApiToolOutput, request_headers::OpenApiCallContext},
    tool_registry::handler::{ToolHandler, ToolHandlerError},
    wire_compat::tool_outcome::ToolOutcome,
};
use betterlite_prompts::arguments::json::Object;
use betterlite_server_mcp::mcp::ops_execution::{
    calls::CallContext,
    local::{LocalCall, LocalToolError, LocalTools},
    managed::{ManagedCall, ManagedError, ManagedTools},
};
use futures_util::future::BoxFuture;
use secrecy::SecretString;
use tokio::sync::OnceCell;

struct Echo(OpenApiCallContext);
impl ToolHandler for Echo {
    fn call<'call>(
        &'call self,
        arguments: &'call Object,
        context: &'call OpenApiCallContext,
    ) -> BoxFuture<'call, Result<OpenApiToolOutput, ToolHandlerError>> {
        Box::pin(async move {
            let value = arguments
                .get("obj")
                .ok_or_else(|| ToolHandlerError::Failed("missing obj".to_owned()))?;
            assert!(context == &self.0, "unexpected tool credentials");
            Ok(OpenApiToolOutput::Text(
                serde_json::to_string(value).unwrap(),
            ))
        })
    }
}
fn echo<'request>(
    ports: &'request Ports,
    name: &str,
    expected: OpenApiCallContext,
) -> Local<'request> {
    let tools = &ports.mcp.core.registry.tools;
    tools.register_tool(name, name, Object::new(), Arc::new(Echo(expected)));
    Local {
        ports,
        failure: OnceCell::new(),
    }
}
fn context() -> CallContext<'static> {
    CallContext {
        auth: None,
        mcp_auth_header: None,
        server_auth_headers: None,
        oauth2_headers: None,
        raw_headers: &[],
        client_ip: None,
        root_path: "",
    }
}
#[tokio::test]
async fn registered_local_tool() {
    let ports = ports();
    let expected = OpenApiCallContext {
        auth_header: Some("caller-token".to_owned()),
        extra_headers: BTreeMap::new(),
        resolved_auth_headers: BTreeMap::new(),
    };
    let executor = echo(&ports, "serialize", expected);
    assert!(executor.exposes("serialize"));
    assert!(!executor.exposes("absent"));
    let header = SecretString::from("caller-token");
    let request = LocalCall {
        context: CallContext {
            mcp_auth_header: Some(header),
            ..context()
        },
        name: "serialize",
        arguments: serde_json::from_str(r#"{"obj":{"answer":42}}"#).unwrap(),
        server: None,
    };
    let outcome = LocalTools::call(&executor, request).await.unwrap();
    assert!(matches!(outcome,ToolOutcome::Text(value) if value.text == r#"{"answer":42}"#));
    let bad = LocalCall {
        context: context(),
        name: "serialize",
        arguments: ToolArguments::new(),
        server: None,
    };
    assert!(
        matches!(LocalTools::call(&executor,bad).await,Err(LocalToolError::Failed(message)) if message=="missing obj")
    );
}

#[test]
fn managed_auth_challenge() {
    use super::execution::managed_error;
    use betterlite_server_mcp::mcp::tool_call::error::{CallError, DispatchError};
    let challenge = CallError::UpstreamAuth {
        status: 401,
        server: "toolsrv".to_owned(),
        www_authenticate: Some("Bearer realm=test".to_owned()),
    };
    let error = managed_error(DispatchError::Call(challenge));
    assert!(
        matches!(error,ManagedError::UpstreamAuth(auth) if auth.status_code==401 && auth.server_name=="toolsrv" && auth.www_authenticate.as_deref()==Some("Bearer realm=test"))
    );
}

#[tokio::test]
async fn missing_managed_tool() {
    use super::{execution::Managed, guard::CallHooks};
    use betterlite_server_mcp::mcp::tool_call::error::DispatchError;
    let executor = &ports();
    let call = ManagedCall {
        context: context(),
        server_name: "unknown",
        name: "serialize",
        arguments: &ToolArguments::new(),
        guardrail_context: None,
    };
    let hooks = Arc::new(CallHooks {
        proxy: Arc::clone(&executor.hooks),
        logger: None,
    });
    let managed = Managed {
        ports: executor,
        hooks: &hooks,
        sink: None,
    };
    assert!(matches!(
        ManagedTools::call(&managed, call).await,
        Err(ManagedError::Dispatch(cause)) if matches!(*cause,DispatchError::Call(_))
    ));
}

use std::slice;

use betterlite_mcp::{
    client::tools::result::{ContentBlock, ToolCallResult},
    registry::servers::{RegistrySettings, ServerRegistry},
    server_record::MCPServer,
};
use chrono::Utc;

use super::startup;
use crate::api::mcp_rest_tool_execution::{failure::ToolCallFailure, ports::ExecuteToolCall};

pub(super) fn tool_server() -> MCPServer {
    serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http"}"#)
        .expect("valid MCP test server")
}

pub(super) fn registry_with(server: MCPServer, rows: Vec<MCPServer>) -> ServerRegistry {
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    ServerRegistry::new(settings, vec![server], rows)
}

pub(super) async fn register_local(
    registry: &McpRegistry,
    server: MCPServer,
    name: &str,
    registered: &str,
) {
    let owner = server.fields.name.clone();
    *registry.servers.write().await = registry_with(server, Vec::new());
    registry
        .owners
        .write()
        .unwrap()
        .mapping
        .insert(name.to_owned(), owner);
    registry.tools.register_tool(
        registered,
        name,
        Object::new(),
        Arc::new(Echo(OpenApiCallContext::default())),
    );
}

#[tokio::test]
async fn local_call_needs_authorized_server() {
    let ports = ports();
    let registry = &ports.mcp.core.registry;
    startup::install(registry, &ports.upstream.listing);
    let server = tool_server();
    register_local(registry, server.clone(), "serialize", "serialize").await;
    let args = serde_json::from_str(r#"{"obj":{"answer":42}}"#).unwrap();
    let result = run_direct(&ports, slice::from_ref(&server), &args)
        .await
        .unwrap();
    let ToolCallResult::Complete(answer) = result else {
        panic!("expected local result")
    };
    assert!(!answer.is_error);
    assert!(
        matches!(answer.content.as_slice(),[ContentBlock::Text(text)] if text.text==r#"{"answer":42}"#)
    );
    let bad = run_direct(&ports, slice::from_ref(&server), &ToolArguments::new())
        .await
        .unwrap();
    assert!(matches!(bad,ToolCallResult::Complete(response) if response.is_error));
    let denied = run_direct(&ports, &[], &args).await;
    assert!(matches!(
        denied,
        Err(ToolCallFailure::Http { status: 403, .. })
    ));
}

use betterlite_server_mcp::mcp::{
    hook_payloads::{GuardrailContext, ToolArguments},
    ops_execution::types::RequestData,
};

use crate::api::mcp_rest_tool_execution::ports::ToolCallPorts as _;
async fn run_direct(
    ports: &Ports,
    allowed: &[MCPServer],
    args: &ToolArguments,
) -> Result<ToolCallResult, ToolCallFailure> {
    use super::direct::Details;
    let request = ExecuteToolCall {
        root: None,
        log: &Details::from(args),
        name: "serialize",
        arguments: args,
        allowed_servers: allowed,
        requested_server_id: "toolsrv",
        auth: None,
        mcp_auth_header: None,
        server_auth_headers: &BTreeMap::new(),
        oauth2_headers: None,
        raw_headers: &[],
        client_ip: None,
        guardrail_context: &GuardrailContext::default(),
        request_data: &RequestData::new(),
        start_time: Utc::now().fixed_offset(),
    };
    ports.execute_mcp_tool(request).await
}

#[tokio::test]
async fn resolves_call_metadata() {
    let data = serde_json::from_str(r#"{"model":"tool","metadata":{"guardrails":["inner"],"tags":["red"]},"guardrails":["outer"]}"#).unwrap();
    let result = ports().resolve_guardrail_context(&data);
    assert_eq!(result.model.as_deref(), Some("tool"));
    assert_eq!(
        serde_json::to_value(result.metadata).unwrap(),
        serde_json::from_str::<JsonValue>(
            r#"{"guardrails":["inner","outer"],"guardrail_config":{},"tags":["red"]}"#
        )
        .unwrap()
    );
}

#[tokio::test]
async fn empty_scope_and_denial() {
    use betterlite_server_mcp::mcp::ops_gateway::{
        backend::{GatewayBackend as _, ScopedCall},
        error::GatewayError,
    };
    let backend = ports();
    let names = ["missing".to_owned()];
    let scope = || ScopedCall {
        auth: None,
        names: Some(&names),
        client_ip: Some("127.0.0.1"),
    };
    assert!(backend.request_scope(scope()).await.unwrap().is_empty());
    assert!(backend.call_scope(scope()).await.unwrap().is_empty());
    assert!(matches!(
        backend.denial(scope()).await,
        GatewayError::Http { status: 403, .. }
    ));
}

#[tokio::test]
async fn oauth_resolution() {
    use betterlite_db::mcp_user_credentials::types::{CredentialType, OAuthCredentialPayload};
    use betterlite_mcp::rest_access::user_tokens::UserTokenReads as _;
    use secrecy::ExposeSecret as _;
    let ports = ports();
    let server:MCPServer=serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http","url":"https://example.invalid/mcp","client_id":"test-client","token_endpoint_auth_method":"client_secret_post","client_secret":"abc"}"#).unwrap();
    check_refresh_request(&ports, &server).await;
    let credential = OAuthCredentialPayload {
        access_token: Some(SecretString::from("valid")),
        expires_at: Some("2099-01-01T00:00:00Z".to_owned()),
        credential_type: CredentialType::Oauth2,
        refresh_token: None,
        connected_at: None,
        scopes: None,
        identity_binding_proof: None,
        server_id: None,
    };
    let selected = ports
        .valid_token("user", &server, Some(credential))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(selected.access_token.unwrap().expose_secret(), "valid");
    assert!(
        ports
            .valid_token("user", &server, None)
            .await
            .unwrap()
            .is_none()
    );
}

async fn check_refresh_request(ports: &Ports, server: &MCPServer) {
    use betterlite_db::oauth_token_resolution::ports::{
        TokenEndpointPost as _, TokenRequestBuilder as _,
    };
    use secrecy::ExposeSecret as _;
    let request = ports.token_request(server).unwrap();
    assert_eq!(request.body["client_id"].expose_secret(), "test-client");
    ports
        .post_token("not a url", &request.headers, &request.body)
        .await
        .unwrap_err();
}

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_server_mcp::mcp::ops_gateway::context::{
    OperationContext, PrepareInput, prepare_context,
};

pub(super) fn operation(caller: UserAPIKeyAuth) -> OperationContext {
    prepare_context(PrepareInput {
        user_api_key_auth: Some(caller),
        mcp_auth_header: None,
        mcp_servers: None,
        mcp_server_auth_headers: None,
        oauth2_headers: None,
        raw_headers: None,
        client_ip: None,
        mcp_proxy_mode: false,
        wire_compat: WireCompat::Legacy,
        protocol_version: None,
    })
}

use std::fs;

use async_trait::async_trait;
use betterlite_mcp::client::tools::progress::ProgressHost as _;
use betterlite_server_mcp::mcp::ops_gateway::operation::ProgressSink;
use betterlite_server_mcp::mcp::tool_listing::alerts::AlertType;
use tracing::{Level, subscriber::set_default};

struct Capture(OnceCell<(u64, Option<u64>)>);

#[async_trait]
impl ProgressSink for Capture {
    async fn report(&self, progress: f64, total: Option<f64>) {
        self.0
            .set((progress.to_bits(), total.map(f64::to_bits)))
            .unwrap();
    }
}

#[tokio::test]
async fn reports_progress() {
    let capture = Capture(OnceCell::new());
    let file = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Arc::new(file.reopen().unwrap()))
        .with_max_level(Level::DEBUG)
        .with_ansi(false)
        .finish();
    let guard = set_default(subscriber);
    let host = Progress(&capture);
    host.report(3.0_f64, Some(4.0_f64)).await.unwrap();
    let expected = (3.0_f64.to_bits(), Some(4.0_f64.to_bits()));
    assert_eq!(capture.0.get(), Some(&expected));
    drop(guard);
    let logs = fs::read_to_string(file.path()).unwrap();
    assert!(logs.contains("MCP tool progress"));
}

use betterlite_server_mcp::mcp::catalog_guard::CatalogAlert;

use crate::proxy_logging::{state::callbacks::install_hooks_service, testing::RecordingProxyHooks};

#[rstest]
#[case::drift(AlertType::PinnedToolsChanged)]
#[case::blocked(AlertType::ToolDescriptionBlocked)]
#[tokio::test]
async fn catalog_delivery_errors_allow_retry(#[case] alert_type: AlertType) {
    let ports = ports();
    let runtime = ports.hooks.logging.slack_alerting();
    let config = format!(
        r#"{{"alerting":["slack"],"alert_types":["{}"]}}"#,
        alert_type.as_str()
    );
    runtime
        .update_values(serde_json::from_str(&config).unwrap())
        .unwrap();
    let alert = CatalogAlert {
        message: "tool change".to_owned(),
        signature: "s1".to_owned(),
    };
    let report = || {
        ports
            .alerts
            .report(("svc", "service"), alert_type, Some(&alert), &ports)
    };
    report().await;
    assert!(runtime.snapshot().delivery.queue.pending().is_empty());
    let webhook = format!(
        r#"{{"alert_to_webhook_url":{{"{}":"https://example.invalid/hooks"}}}}"#,
        alert_type.as_str()
    );
    runtime
        .update_values(serde_json::from_str(&webhook).unwrap())
        .unwrap();
    report().await;
    report().await;
    let pending = runtime.snapshot().delivery.queue.pending();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].payload.text.contains("tool change"));
}

#[tokio::test]
async fn local_openapi_uses_server_credentials() {
    let ports = ports();
    let server = serde_json::from_str(
        r#"{
        "server_id":"inventory","name":"inventory","alias":"shop","transport":"http",
        "url":"https://example.invalid","spec_path":"openapi.json",
        "auth_type":"true_passthrough","extra_headers":["X-Trace","Authorization"]
    }"#,
    )
    .unwrap();
    let name = "shop-get_stock";
    let executor = echo(&ports, name, selected_openapi_context());
    let bearer = SecretString::from("Bearer selected");
    let account = SecretString::from("owner");
    let headers = BTreeMap::from([
        ("Authorization".to_owned(), bearer),
        ("X-Account".to_owned(), account),
    ]);
    let credentials = BTreeMap::from([("shop".to_owned(), headers)]);
    let caller = SecretString::from("Bearer caller");
    let trace = SecretString::from("trace");
    let raw = [
        ("authorization".to_owned(), caller),
        ("x-trace".to_owned(), trace),
    ];
    let request = LocalCall {
        context: CallContext {
            mcp_auth_header: Some(SecretString::from("fallback")),
            server_auth_headers: Some(&credentials),
            raw_headers: &raw,
            ..context()
        },
        name,
        arguments: serde_json::from_str(r#"{"obj":"authorized"}"#).unwrap(),
        server: Some(&server),
    };
    let outcome = LocalTools::call(&executor, request).await.unwrap();
    assert!(matches!(outcome, ToolOutcome::Text(value) if value.text == "\"authorized\""));
}

fn selected_openapi_context() -> OpenApiCallContext {
    OpenApiCallContext {
        auth_header: Some("Bearer selected".to_owned()),
        extra_headers: BTreeMap::from([
            ("X-Trace".to_owned(), "trace".to_owned()),
            ("X-Account".to_owned(), "owner".to_owned()),
        ]),
        resolved_auth_headers: BTreeMap::from([(
            "Authorization".to_owned(),
            "Bearer selected".to_owned(),
        )]),
    }
}

async fn call_local_oauth(server: MCPServer, hooks: Arc<RecordingProxyHooks>) -> Response {
    let state = state_for(&master_key_config());
    install_hooks_service(&state.shared.proxy_logging, hooks);
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    let registry = &state.shared.mcp_registry;
    register_local(registry, server, "get_stock", "shop-get_stock").await;
    let request = Request::post("/mcp-rest/tools/call")
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"server_id":"inventory","name":"shop-get_stock","arguments":{"obj":"stock"}}"#,
        ))
        .unwrap();
    application.oneshot(request).await.unwrap()
}

use crate::guardrails::callback_caps::errors::ProxyHookError;

#[tokio::test]
async fn local_openapi_relays_oauth_challenge() {
    let server = serde_json::from_str(r#"{"server_id":"inventory","name":"shop","transport":"http","url":"https://example.invalid","spec_path":"openapi.json","auth_type":"oauth2","oauth2_flow":"authorization_code","allow_all_keys":true,"available_on_public_internet":true}"#).unwrap();
    let hooks = Arc::new(RecordingProxyHooks::default());
    let response = call_local_oauth(server, Arc::clone(&hooks)).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers()[header::WWW_AUTHENTICATE],
        "Bearer resource_metadata=\"/.well-known/oauth-protected-resource/mcp/shop\""
    );
    assert_eq!(
        json_body(response).await,
        serde_json::from_str::<JsonValue>(r#"{"detail":"Unauthorized"}"#).unwrap()
    );
    assert_eq!(hooks.calls().failures, 1);
    let handed = hooks.handed_failures();
    assert!(matches!(
        &handed.first().unwrap().error,
        ProxyHookError::Other(message) if message == "Unauthorized"
    ));
}

#[tokio::test]
async fn local_oauth_outage_runs_failure_hook() {
    use betterlite_http_fixture::{reply::reply, server::serve_each};

    let upstream = serve_each(vec![reply("503 Service Unavailable", &[], "")]).unwrap();
    let server = serde_json::from_str(&format!(
        r#"{{"server_id":"inventory","name":"shop","transport":"http","url":"https://example.invalid","spec_path":"openapi.json","auth_type":"oauth2","oauth2_flow":"client_credentials","client_id":"machine","client_secret":"fixture-secret","token_url":"http://{}/token","allow_all_keys":true,"available_on_public_internet":true}}"#,
        upstream.address
    ))
    .unwrap();
    let hooks = Arc::new(RecordingProxyHooks::default());
    let response = call_local_oauth(server, Arc::clone(&hooks)).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!response.headers().contains_key(header::WWW_AUTHENTICATE));
    let data = json_body(response).await;
    let detail =
        "upstream unavailable: OAuth2 token endpoint failed: token endpoint returned HTTP 503";
    assert_eq!(data["detail"], detail);
    assert_eq!(hooks.calls().failures, 1);
    let handed = hooks.handed_failures();
    assert!(
        matches!(&handed.first().unwrap().error, ProxyHookError::Other(message) if message == detail)
    );
    let calls = upstream.finish().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(
        calls
            .first()
            .unwrap()
            .body
            .contains("grant_type=client_credentials")
    );
}

#[rstest]
#[case::list("GET", "/mcp-rest/tools/list")]
#[case::call("POST", "/mcp-rest/tools/call")]
#[tokio::test]
async fn disallowed_client_detail(#[case] method: &str, #[case] path: &str) {
    let state = state_for(&master_key_config());
    let settings = serde_json::from_str(r#"{"mcp_allowed_clients":[{"alias":"trusted","value":"abc"}],"mcp_client_id_header":"x-client"}"#).unwrap();
    state
        .shared
        .general_settings
        .state
        .config
        .lock()
        .await
        .general_settings
        .load_yaml(settings);
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-client", "other")
        .body(Body::from("{}"))
        .unwrap();
    let response = router(state, Router::new(), Router::new())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = json_body(response).await;
    assert_eq!(body["detail"]["error"], "Forbidden");
    assert!(
        body["detail"]["details"]
            .as_str()
            .unwrap()
            .contains("other")
    );
}

use crate::api::mcp_rest_tool_execution::ports::{
    CallLog, ToolCallLogs as _, VirtualToolCallRequest,
};
use betterlite_mcp::rest_access::headers::McpRequestHeaders;

#[tokio::test]
async fn virtual_openapi_challenge() {
    let ports = ports();
    let server=serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http","url":"https://example.invalid","spec_path":"openapi.json","auth_type":"oauth2","oauth2_flow":"authorization_code","allow_all_keys":true,"available_on_public_internet":true}"#).unwrap();
    let registry = &ports.mcp.core.registry;
    register_local(registry, server, "get_stock", "toolsrv-get_stock").await;
    let key = authorized_user();
    let data = RequestData::new();
    let log = ports.failure_log(&data);
    let request = VirtualToolCallRequest {
        tool_name: "toolsrv-get_stock",
        arguments: &data,
        root: None,
        log: log.as_ref(),
        client_ip: None,
        auth: &key,
        mcp: &McpRequestHeaders {
            raw_headers: BTreeMap::new(),
            mcp_auth_header: None,
            server_auth_headers: BTreeMap::new(),
        },
        oauth2_headers: &BTreeMap::new(),
        guardrail_context: &GuardrailContext::default(),
        request_data: &data,
    };
    let failed = Box::pin(ports.virtual_tool_call(request))
        .await
        .unwrap_err();
    let reply = failed.reply(None);
    assert_eq!(reply.status, 401);
    assert!(reply.headers.iter().any(
        |(name, value)| name.eq_ignore_ascii_case("WWW-Authenticate")
            && value
                == "Bearer resource_metadata=\"/.well-known/oauth-protected-resource/mcp/toolsrv\""
    ));
}

pub(super) async fn filtered_ports(mode: &str, raw: bool) -> Ports {
    guardrail_ports(&format!(
        "guardrails:
  - guardrail_name: filter
    litellm_params:
      guardrail: litellm_content_filter
      mode: {mode}
      scan_raw_request: {raw}
      default_on: true
      blocked_words: [{{keyword: forbidden, action: BLOCK}}]"
    ))
    .await
}

pub(super) async fn guardrail_ports(yaml: &str) -> Ports {
    use crate::app::{callbacks::start, tests::started_state};
    use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap();
    let state = Box::pin(started_state(&config)).await;
    start_from_config(
        &state.shared.guardrails.runtime,
        &config.sections.guardrail_params,
    )
    .await
    .unwrap();
    start(&state).await.unwrap();
    ports_for(&state)
}

pub(super) async fn install_managed(services: &Ports, server: &MCPServer) {
    let registry = &services.mcp.core.registry;
    *registry.servers.write().await = registry_with(server.clone(), Vec::new());
    registry
        .owners
        .write()
        .unwrap()
        .mapping
        .insert("serialize".to_owned(), "toolsrv".to_owned());
}

pub(super) fn authorized_user() -> UserAPIKeyAuth {
    use betterlite_auth::resolved_key::auth::AuthInput;
    let data=serde_json::from_str(r#"{"user_id":"user","object_permission":{"object_permission_id":"perm","mcp_servers":["toolsrv"],"mcp_tool_search_enabled":true}}"#).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(data)).unwrap()
}

pub(super) struct ManagedProbe<'call> {
    pub ports: &'call Ports,
    pub server: &'call MCPServer,
    pub caller: &'call UserAPIKeyAuth,
    pub root: Option<&'call str>,
    pub arguments: &'call RequestData,
}

impl ManagedProbe<'_> {
    async fn reject_virtual(
        &self,
        log: &dyn CallLog,
        raw_headers: BTreeMap<String, SecretString>,
    ) -> ToolCallFailure {
        let call = VirtualToolCallRequest {
            tool_name: "toolsrv-serialize",
            arguments: self.arguments,
            root: self.root,
            log,
            client_ip: None,
            auth: self.caller,
            mcp: &McpRequestHeaders {
                raw_headers,
                mcp_auth_header: None,
                server_auth_headers: BTreeMap::new(),
            },
            oauth2_headers: &BTreeMap::new(),
            guardrail_context: &GuardrailContext::default(),
            request_data: &RequestData::new(),
        };
        self.ports.virtual_tool_call(call).await.unwrap_err()
    }

    pub(super) async fn reject(&self, nested: bool, log: &dyn CallLog) -> ToolCallFailure {
        let raw = [("mcp-session-id".to_owned(), SecretString::from("session"))];
        if nested {
            return self.reject_virtual(log, BTreeMap::from(raw)).await;
        }
        let direct = ExecuteToolCall {
            name: "toolsrv-serialize",
            arguments: self.arguments,
            root: self.root,
            log: log.logging(),
            client_ip: None,
            allowed_servers: slice::from_ref(self.server),
            requested_server_id: "toolsrv",
            auth: Some(self.caller),
            mcp_auth_header: None,
            server_auth_headers: &BTreeMap::new(),
            oauth2_headers: None,
            raw_headers: &raw,
            guardrail_context: &GuardrailContext::default(),
            request_data: &RequestData::new(),
            start_time: Utc::now().fixed_offset(),
        };
        self.ports.execute_mcp_tool(direct).await.unwrap_err()
    }
}
