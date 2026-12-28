#![cfg(test)]

use crate::routes::tests::{router, state_for};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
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
async fn empty_list_wraps_access_denial() {
    let request = Request::get("/mcp-rest/tools/list")
        .header(header::AUTHORIZATION, "Bearer sk-mcp-master")
        .body(Body::empty())
        .unwrap();
    let response = app().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    let result: JsonValue = serde_json::from_slice(&body).unwrap();
    assert_eq!(result.get("tools"), Some(&serde_json::json!([])));
    assert_eq!(
        result.get("error"),
        Some(&serde_json::json!("unexpected_error"))
    );
}

#[tokio::test]
async fn named_list_keeps_access_denial_status() {
    let request = Request::get("/mcp-rest/tools/list?server_id=missing")
        .header(header::AUTHORIZATION, "Bearer sk-mcp-master")
        .body(Body::empty())
        .unwrap();
    let response = app().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    let result: JsonValue = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        result.pointer("/detail/error").and_then(JsonValue::as_str),
        Some("access_denied")
    );
}

pub(super) fn ports() -> Ports {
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

use super::{execution::Local, tool_reply};

#[rstest]
#[case::absent(
    r#"{"content":[{"type":"text","text":"failed"}],"isError":true}"#,
    r#"{"content":[{"type":"text","text":"failed","_meta":null,"annotations":null}],"isError":true,"_meta":null,"structuredContent":null,"resultType":"complete"}"#
)]
#[case::present(
    r#"{"content":[{"type":"text","text":"ok","_meta":{"id":"text"},"annotations":{"audience":["user"],"priority":null,"lastModified":null}}],"isError":false,"_meta":{"id":"upstream"},"structuredContent":{"ok":true}}"#,
    r#"{"content":[{"type":"text","text":"ok","_meta":{"id":"text"},"annotations":{"audience":["user"],"priority":null,"lastModified":null}}],"isError":false,"_meta":{"id":"upstream"},"structuredContent":{"ok":true},"resultType":"complete"}"#
)]
#[tokio::test]
async fn tool_reply_serializes_metadata(#[case] input: &'static str, #[case] expected: &str) {
    let response = tool_reply(axum::response::Response::new(Body::from(input))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body, serde_json::from_str::<JsonValue>(expected).unwrap());
}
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
use std::sync::{Arc, OnceLock};

struct Echo(OpenApiCallContext);
impl ToolHandler for Echo {
    fn call<'call>(
        &'call self,
        args: &'call Object,
        input: &'call OpenApiCallContext,
    ) -> BoxFuture<'call, Result<OpenApiToolOutput, ToolHandlerError>> {
        Box::pin(async move {
            let value = args
                .get("obj")
                .ok_or_else(|| ToolHandlerError::Failed("missing obj".to_owned()))?;
            assert!(input == &self.0, "unexpected tool credentials");
            Ok(OpenApiToolOutput::Text(
                serde_json::to_string(value).unwrap(),
            ))
        })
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
    ports.mcp.core.registry.tools.register_tool(
        "serialize",
        "serialize",
        Object::new(),
        Arc::new(Echo(expected)),
    );
    let executor = Local {
        ports: &ports,
        failure: OnceLock::new(),
    };
    assert!(executor.exposes("serialize"));
    assert!(!executor.exposes("absent"));
    use secrecy::SecretString;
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
        arguments: Default::default(),
        server: None,
    };
    assert!(
        matches!(LocalTools::call(&executor,bad).await,Err(LocalToolError::Failed(message)) if message=="missing obj")
    );
}

#[tokio::test]
async fn missing_managed_tool() {
    let executor = &ports();
    let call = ManagedCall {
        context: context(),
        server_name: "unknown",
        name: "serialize",
        arguments: &Default::default(),
        guardrail_context: None,
    };
    assert!(matches!(
        ManagedTools::call(&executor, call).await,
        Err(ManagedError::Failed(_))
    ));
}

use super::startup;
use crate::api::mcp_rest_tool_execution::{failure::ToolCallFailure, ports::ExecuteToolCall};
use betterlite_mcp::{
    client::tools::result::{ContentBlock, ToolCallResult},
    registry::servers::{RegistrySettings, ServerRegistry},
    server_record::MCPServer,
};
use chrono::Utc;
use std::slice;

#[tokio::test]
async fn local_call_needs_authorized_server() {
    let ports = ports();
    let registry = &ports.mcp.core.registry;
    startup::install(registry, &ports.upstream.listing);
    registry.tools.register_tool(
        "serialize",
        "serialize",
        Object::new(),
        Arc::new(Echo(OpenApiCallContext::default())),
    );
    let server: MCPServer =
        serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http"}"#)
            .unwrap();
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *registry.servers.write().await =
        ServerRegistry::new(settings, vec![server.clone()], Vec::new());
    {
        let mut owners = registry.owners.write().unwrap();
        owners
            .mapping
            .insert("serialize".to_owned(), "toolsrv".to_owned());
    }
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
    let bad = run_direct(&ports, slice::from_ref(&server), &Default::default())
        .await
        .unwrap();
    assert!(matches!(bad,ToolCallResult::Complete(response) if response.is_error));
    let denied = run_direct(&ports, &[], &args).await;
    assert!(matches!(
        denied,
        Err(ToolCallFailure::Http { status: 403, .. })
    ));
}

use betterlite_server_mcp::mcp::hook_payloads::ToolArguments;
async fn run_direct(
    ports: &Ports,
    allowed: &[MCPServer],
    args: &ToolArguments,
) -> Result<ToolCallResult, ToolCallFailure> {
    let request = ExecuteToolCall {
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
        guardrail_context: &Default::default(),
        request_data: &Default::default(),
        start_time: Utc::now().fixed_offset(),
    };
    use crate::api::mcp_rest_tool_execution::ports::ToolCallPorts as _;
    ports.execute_mcp_tool(request).await
}

#[tokio::test]
async fn resolves_call_metadata() {
    use crate::api::mcp_rest_tool_execution::ports::ToolCallPorts as _;
    let data = serde_json::from_str(r#"{"model":"tool","metadata":{"guardrails":["inner"],"tags":["red"]},"guardrails":["outer"]}"#).unwrap();
    let result = ports().resolve_guardrail_context(&data);
    assert_eq!(result.model.as_deref(), Some("tool"));
    assert_eq!(
        serde_json::to_value(result.metadata).unwrap(),
        serde_json::json!({"guardrails":["inner","outer"],"guardrail_config":{},"tags":["red"]})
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
async fn outcome_status_and_count() {
    let list = ports();
    let ok = list.outcome_wire_value(&ServerOutcome::Ok { tool_count: 4 });
    assert_eq!(
        (ok.status, ok.tool_count, ok.http_status),
        ("ok", Some(4), None)
    );
    let fault = list.outcome_wire_value(&ServerOutcome::Fault(ListFault {
        tag: FaultTag::Forbidden,
        status_code: Some(403),
    }));
    assert_eq!(
        (fault.status, fault.tool_count, fault.http_status),
        ("forbidden", None, Some(403))
    );
}

#[tokio::test]
async fn oauth_resolution() {
    use betterlite_db::{
        mcp_user_credentials::types::{CredentialType, OAuthCredentialPayload},
        oauth_token_resolution::ports::{TokenEndpointPost as _, TokenRequestBuilder as _},
    };
    use betterlite_mcp::rest_access::user_tokens::UserTokenReads as _;
    use secrecy::{ExposeSecret as _, SecretString};
    let ports = ports();
    let server:MCPServer=serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http","url":"https://example.invalid/mcp","client_id":"test-client","token_endpoint_auth_method":"client_secret_post","client_secret":"abc"}"#).unwrap();
    let request = ports.token_request(&server).unwrap();
    assert_eq!(
        request.body.get("client_id").unwrap().expose_secret(),
        "test-client"
    );
    assert!(
        ports
            .post_token("not a url", &request.headers, &request.body)
            .await
            .is_err()
    );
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

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_server_mcp::mcp::ops_gateway::context::OperationContext;

pub(super) fn operation(caller: UserAPIKeyAuth) -> OperationContext {
    OperationContext {
        user_api_key_auth: Some(caller),
        client_ip: None,
        mcp_servers: None,
        mcp_auth_header: None,
        mcp_server_auth_headers: None,
        oauth2_headers: None,
        raw_headers: Vec::new(),
        mcp_proxy_mode: false,
        wire_compat: WireCompat::Legacy,
        protocol_version: None,
        diagnostics: None,
    }
}

use betterlite_mcp::client::tools::progress::ProgressHost as _;
use betterlite_server_mcp::mcp::tool_listing::alerts::AlertType;
use std::fs;
use tracing::{Level, subscriber::set_default};

#[tokio::test]
async fn reports_progress() {
    let ports = ports();
    let file = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Arc::new(file.reopen().unwrap()))
        .with_max_level(Level::DEBUG)
        .with_ansi(false)
        .finish();
    let guard = set_default(subscriber);
    ports.report(3.0, Some(4.0)).await.unwrap();
    drop(guard);
    let logs = fs::read_to_string(file.path()).unwrap();
    assert!(logs.contains("MCP tool progress"));
}

use crate::proxy_logging::{state::callbacks::install_hooks_service, testing::RecordingProxyHooks};
use betterlite_server_mcp::mcp::catalog_guard::CatalogAlert;

#[rstest]
#[case::drift(AlertType::PinnedToolsChanged)]
#[case::blocked(AlertType::ToolDescriptionBlocked)]
#[tokio::test]
async fn catalog_delivery_errors_allow_retry(#[case] alert_type: AlertType) {
    let ports = ports();
    let runtime = ports.hooks.logging.slack_alerting();
    let config = serde_json::json!({"alerting":["slack"],"alert_types":[alert_type.as_str()]});
    runtime
        .update_values(serde_json::from_value(config).unwrap())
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
    let webhook = serde_json::json!({"alert_to_webhook_url":{(alert_type.as_str()):"https://example.invalid/hooks"}});
    runtime
        .update_values(serde_json::from_value(webhook).unwrap())
        .unwrap();
    report().await;
    report().await;
    let pending = runtime.snapshot().delivery.queue.pending();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].payload.text.contains("tool change"));
}

#[tokio::test]
async fn local_openapi_uses_server_credentials() {
    use secrecy::SecretString;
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
    let expected = OpenApiCallContext {
        auth_header: Some("Bearer selected".to_owned()),
        extra_headers: BTreeMap::from([
            ("X-Trace".to_owned(), "trace".to_owned()),
            ("X-Account".to_owned(), "owner".to_owned()),
        ]),
        resolved_auth_headers: BTreeMap::from([(
            "Authorization".to_owned(),
            "Bearer selected".to_owned(),
        )]),
    };
    ports.mcp.core.registry.tools.register_tool(
        name,
        "Check stock",
        Object::new(),
        Arc::new(Echo(expected)),
    );
    let credentials = BTreeMap::from([(
        "shop".to_owned(),
        BTreeMap::from([
            (
                "Authorization".to_owned(),
                SecretString::from("Bearer selected"),
            ),
            ("X-Account".to_owned(), SecretString::from("owner")),
        ]),
    )]);
    let raw = [
        (
            "authorization".to_owned(),
            SecretString::from("Bearer caller"),
        ),
        ("x-trace".to_owned(), SecretString::from("trace")),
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
    let executor = Local {
        ports: &ports,
        failure: OnceLock::new(),
    };
    let outcome = LocalTools::call(&executor, request).await.unwrap();
    assert!(matches!(outcome, ToolOutcome::Text(value) if value.text == "\"authorized\""));
}

async fn call_local_oauth(
    server: MCPServer,
    hooks: Arc<RecordingProxyHooks>,
) -> axum::response::Response {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-mcp-master}")
    .unwrap();
    let state = state_for(&config);
    install_hooks_service(&state.shared.proxy_logging, hooks);
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    let registry = &state.shared.mcp_registry;
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *registry.servers.write().await = ServerRegistry::new(settings, vec![server], Vec::new());
    registry
        .owners
        .write()
        .unwrap()
        .mapping
        .insert("get_stock".to_owned(), "shop".to_owned());
    registry.tools.register_tool(
        "shop-get_stock",
        "Check stock",
        Object::new(),
        Arc::new(Echo(OpenApiCallContext::default())),
    );
    let request = Request::post("/mcp-rest/tools/call")
        .header(header::AUTHORIZATION, "Bearer sk-mcp-master")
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
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<JsonValue>(&body).unwrap(),
        serde_json::json!({"detail":"Unauthorized"})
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
    let server = serde_json::from_value(serde_json::json!({
        "server_id":"inventory", "name":"shop", "transport":"http",
        "url":"https://example.invalid", "spec_path":"openapi.json",
        "auth_type":"oauth2", "oauth2_flow":"client_credentials", "client_id":"machine",
        "client_secret":"fixture-secret", "token_url":format!("http://{}/token", upstream.address),
        "allow_all_keys":true, "available_on_public_internet":true
    }))
    .unwrap();
    let hooks = Arc::new(RecordingProxyHooks::default());
    let response = call_local_oauth(server, Arc::clone(&hooks)).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!response.headers().contains_key(header::WWW_AUTHENTICATE));
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    let data: JsonValue = serde_json::from_slice(&body).unwrap();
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
