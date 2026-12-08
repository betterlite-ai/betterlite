#![cfg(test)]

mod support;

use std::sync::Arc;

use betterlite_logging::otel::plumbing::context::context_slots::{
    AnchoredSpan, McpTransportSpan, RequestTraceContext,
};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::wire_compat::capabilities::policy::GatewayVersionPolicy;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_prompts::arguments::json::{Json, Object};
use opentelemetry::trace::{SpanContext, SpanId, TraceFlags, TraceId, TraceState};
use rmcp::ServerHandler as _;
use rmcp::model::{NumberOrString, ProgressToken, ProtocolVersion};
use rstest::rstest;

use self::support::{
    FakeOperations, OperationKind, PeerHarness, Reply, Session, TEST_AUTH_KEY, TEST_CLIENT_IP,
    TEST_RAW_HEADER, TEST_SERVER, TEST_SERVER_SECRET, TEST_TOKEN, WireMessage,
    authenticated_session, capture_logs, message_meta,
};
use super::progress::HostProgress;
use crate::mcp::gateway_server::GatewayServer;
use crate::mcp::gateway_server::init_options::{
    InitOverrides, LITELLM_MCP_SERVER_NAME, LITELLM_MCP_SERVER_VERSION,
};
use crate::mcp::message_tracing::{MessageTrace, MessageTraceScope, meta_carrier};
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::operation::ProgressSink as _;

const TRACEPARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-00f0671c9d02b7e4-01";
const TRACESTATE: &str = "test=state";
const PROGRESS_TOKEN: &str = "test-progress-token";

const DISCOVER: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"#,
    r#""io.modelcontextprotocol/protocolVersion":"2026-07-28","#,
    r#""io.modelcontextprotocol/clientCapabilities":{},"progressToken":"test-progress-token"}}}"#
);
const TOOLS_LIST: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
const TOOLS_LIST_JUNE: &str = concat!(
    r#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{"_meta":{"#,
    r#""io.modelcontextprotocol/protocolVersion":"2025-06-18"}}}"#
);
const TOOLS_CALL: &str = concat!(
    r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","#,
    r#""params":{"name":"test-tool","arguments":{"test-key":"test-value"}}}"#
);
const TOOLS_CALL_PROGRESS: &str = concat!(
    r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"test-tool","#,
    r#""arguments":{},"_meta":{"progressToken":"test-progress-token"}}}"#
);
const TOOLS_CALL_MODERN: &str = concat!(
    r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"test-tool","#,
    r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","#,
    r#""io.modelcontextprotocol/clientCapabilities":{},"progressToken":"test-progress-token"}}}"#
);
const PROMPTS_LIST: &str = r#"{"jsonrpc":"2.0","id":7,"method":"prompts/list","params":{}}"#;
const PROMPTS_GET: &str = concat!(
    r#"{"jsonrpc":"2.0","id":8,"method":"prompts/get","params":{"name":"test-prompt","#,
    r#""arguments":{"test-argument":"test-value"}}}"#
);
const PROMPTS_GET_BAD_ARGUMENT: &str = concat!(
    r#"{"jsonrpc":"2.0","id":9,"method":"prompts/get","params":{"name":"test-prompt","#,
    r#""arguments":{"test-argument":7}}}"#
);
const RESOURCES_LIST: &str = r#"{"jsonrpc":"2.0","id":10,"method":"resources/list","params":{}}"#;
const TEMPLATES_LIST: &str =
    r#"{"jsonrpc":"2.0","id":11,"method":"resources/templates/list","params":{}}"#;
const RESOURCES_READ: &str = concat!(
    r#"{"jsonrpc":"2.0","id":12,"method":"resources/read","#,
    r#""params":{"uri":"test://resource"}}"#
);
const RESOURCES_READ_BAD_URI: &str = concat!(
    r#"{"jsonrpc":"2.0","id":13,"method":"resources/read","#,
    r#""params":{"uri":"not a uri"}}"#
);
const INITIALIZE_JUNE: &str = concat!(
    r#"{"jsonrpc":"2.0","id":14,"method":"initialize","params":{"#,
    r#""protocolVersion":"2025-06-18","capabilities":{},"#,
    r#""clientInfo":{"name":"test-client","version":"1.0.0"}}}"#
);
const INITIALIZE_JULY: &str = concat!(
    r#"{"jsonrpc":"2.0","id":15,"method":"initialize","params":{"#,
    r#""protocolVersion":"2026-07-28","capabilities":{},"#,
    r#""clientInfo":{"name":"test-client","version":"1.0.0"}}}"#
);
const INITIALIZE_BAD_TOKEN: &str = concat!(
    r#"{"jsonrpc":"2.0","id":16,"method":"initialize","params":{"#,
    r#""protocolVersion":"2025-11-25","capabilities":{},"#,
    r#""clientInfo":{"name":"test-client","version":"1.0.0"},"_meta":{"progressToken":1.5}}}"#
);

fn start() -> Session {
    Session::start(FakeOperations::new(), McpContext::default())
}

fn modern_policy() -> GatewayVersionPolicy {
    GatewayVersionPolicy {
        versions: vec![
            SpecVersion::Mar2025,
            SpecVersion::Nov2025,
            SpecVersion::Jul2026,
        ],
    }
}

fn start_modern() -> Session {
    Session::start_with_policy(
        FakeOperations::new(),
        McpContext::default(),
        modern_policy(),
    )
}

fn proxy_context() -> McpContext {
    McpContext {
        request_scope: http::Extensions::new(),
        active_toolset_id: None,
        initialize_instructions: None,
        gateway_server_name: None,
        proxy_mode: true,
    }
}

fn http_error(encoded_detail: &str) -> GatewayError {
    let detail = serde_json::from_str(encoded_detail).expect("the HTTP detail fixture parses");
    GatewayError::Http {
        status: 500,
        detail,
    }
}

fn span_context() -> SpanContext {
    SpanContext::new(
        TraceId::from_hex("0af7651916cd43dd8448eb211c80319c").expect("the trace id parses"),
        SpanId::from_hex("00f0671c9d02b7e4").expect("the span id parses"),
        TraceFlags::SAMPLED,
        false,
        TraceState::default(),
    )
}

fn progress_token() -> ProgressToken {
    ProgressToken(NumberOrString::String(Arc::from(PROGRESS_TOKEN)))
}

// rmcp asks get_info for the server's identity when a transport needs it, before any request runs
#[test]
fn get_info_answers_the_litellm_identity_and_the_session_capabilities() {
    let server = GatewayServer::new(
        FakeOperations::new(),
        authenticated_session(),
        InitOverrides::default(),
        McpContext::default(),
    );
    let info = server.get_info();
    assert_eq!(
        info.protocol_version,
        ProtocolVersion::LATEST_WITH_INITIALIZE
    );
    assert_eq!(info.server_info.name, LITELLM_MCP_SERVER_NAME);
    assert_eq!(info.server_info.version, LITELLM_MCP_SERVER_VERSION);
    info.capabilities.tools.expect("tools are advertised");
}

#[tokio::test]
async fn discover_dispatches_the_session_context_without_progress() {
    let mut session = start_modern();
    let response = session.call(DISCOVER).await;
    let result = response.result.expect("discover answers");
    assert_eq!(
        result.supported_versions,
        Some(vec![String::from("2025-11-25"), String::from("2025-06-18")])
    );
    assert_eq!(result.result_type.as_deref(), Some("complete"));
    assert_eq!(result.cache_scope.as_deref(), Some("private"));
    assert_eq!(result.ttl_ms, Some(0));
    assert_eq!(result.instructions.as_deref(), Some("test instructions"));
    assert_eq!(
        message_meta(result.meta.as_ref(), "test-key"),
        Some(Json::Text(String::from("test-value")))
    );
    let records = session.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, OperationKind::Discover);
    assert_eq!(records[0].protocol_version.as_deref(), Some("2026-07-28"));
    assert_eq!(records[0].wire_compat, WireCompat::Modern);
    assert!(!records[0].has_progress);
    session.close().await;
}

#[tokio::test]
async fn lists_tools_dispatches_the_session_context() {
    let mut session = start();
    let response = session.call(TOOLS_LIST).await;
    assert!(response.error.is_none());
    assert!(response.result.is_some());
    let records = session.records();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.kind, OperationKind::ListTools);
    assert_eq!(record.protocol_version.as_deref(), Some("2025-03-26"));
    assert_eq!(record.wire_compat, WireCompat::Legacy);
    assert!(!record.proxy_mode);
    assert!(!record.has_progress);
    assert_eq!(record.client_ip.as_deref(), Some(TEST_CLIENT_IP));
    let servers = record.servers.as_ref().expect("the servers travel");
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0], TEST_SERVER);
    assert_eq!(record.auth_header.as_deref(), Some(TEST_TOKEN));
    assert_eq!(record.server_header.as_deref(), Some(TEST_SERVER_SECRET));
    assert_eq!(record.raw_header.as_deref(), Some(TEST_RAW_HEADER));
    let auth = record.auth_json.as_deref().expect("the auth travels");
    assert!(auth.contains(TEST_AUTH_KEY));
    session.close().await;
}

#[tokio::test]
async fn lists_tools_converts_the_wire_tools() {
    let mut session = start();
    let text = session.call_text(TOOLS_LIST).await;
    let response: WireMessage = serde_json::from_str(&text).expect("the response parses");
    let result = response.result.expect("tools/list answers");
    let tools = result.tools.expect("the listing carries tools");
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0].name, "test-tool");
    assert_eq!(tools[0].description.as_deref(), Some("test tool"));
    let schema = tools[0]
        .input_schema
        .as_ref()
        .expect("the tool keeps its schema");
    assert_eq!(
        schema.get("type"),
        Some(&Json::Text(String::from("object")))
    );
    assert_eq!(
        message_meta(tools[0].meta.as_ref(), "test-key"),
        Some(Json::Text(String::from("test-tool-meta")))
    );
    assert_eq!(tools[1].name, "test-bare-tool");
    assert_eq!(tools[1].input_schema, Some(Object::new()));
    assert_eq!(result.next_cursor.as_deref(), Some("test-cursor"));
    assert_eq!(
        message_meta(result.meta.as_ref(), "test-key"),
        Some(Json::Text(String::from("test-value")))
    );
    assert!(!text.contains("taskSupport"));
    session.close().await;
}

#[tokio::test]
async fn calls_tools_dispatches_the_name_and_arguments() {
    let mut session = start();
    let response = session.call(TOOLS_CALL).await;
    assert!(response.error.is_none());
    let records = session.records();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.kind, OperationKind::CallTool);
    assert_eq!(record.tool_name.as_deref(), Some("test-tool"));
    let arguments = record
        .tool_arguments
        .as_ref()
        .expect("the arguments travel");
    assert_eq!(arguments.len(), 1);
    assert_eq!(
        arguments.get("test-key"),
        Some(&DecisionJson::Text(String::from("test-value")))
    );
    assert!(!record.has_progress);
    session.close().await;
}

#[tokio::test]
async fn calls_tools_converts_the_wire_result() {
    let mut session = start();
    let response = session.call(TOOLS_CALL).await;
    let result = response.result.expect("tools/call answers");
    let content = result.content.expect("the tool result carries content");
    assert_eq!(content.len(), 1);
    assert_eq!(content[0].kind.as_deref(), Some("text"));
    assert_eq!(content[0].text.as_deref(), Some("test tool result"));
    assert_eq!(result.is_error, Some(false));
    assert_eq!(
        message_meta(result.meta.as_ref(), "test-key"),
        Some(Json::Text(String::from("test-value")))
    );
    session.close().await;
}

#[tokio::test]
async fn lists_prompts_dispatches_and_converts_the_result() {
    let mut session = start();
    let response = session.call(PROMPTS_LIST).await;
    let result = response.result.expect("prompts/list answers");
    let prompts = result.prompts.expect("the listing carries prompts");
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].name, "test-prompt");
    assert_eq!(prompts[0].description.as_deref(), Some("test prompt"));
    assert_eq!(result.next_cursor.as_deref(), Some("test-cursor"));
    assert_eq!(
        message_meta(result.meta.as_ref(), "test-key"),
        Some(Json::Text(String::from("test-value")))
    );
    let records = session.records();
    assert_eq!(records[0].kind, OperationKind::ListPrompts);
    assert!(!records[0].has_progress);
    session.close().await;
}

#[tokio::test]
async fn gets_prompts_with_arguments_and_converts_messages() {
    let mut session = start();
    let response = session.call(PROMPTS_GET).await;
    let result = response.result.expect("prompts/get answers");
    assert_eq!(
        result.description.as_deref(),
        Some("test prompt description")
    );
    let messages = result.messages.expect("the prompt carries messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role, "user");
    assert_eq!(messages[0].content.kind.as_deref(), Some("text"));
    assert_eq!(
        messages[0].content.text.as_deref(),
        Some("test prompt message")
    );
    let records = session.records();
    assert_eq!(records[0].kind, OperationKind::GetPrompt);
    assert_eq!(records[0].prompt_name.as_deref(), Some("test-prompt"));
    let arguments = records[0]
        .prompt_arguments
        .as_ref()
        .expect("the prompt arguments travel");
    assert_eq!(
        arguments.get("test-argument").map(String::as_str),
        Some("test-value")
    );
    session.close().await;
}

#[tokio::test]
async fn lists_resources_dispatches_and_converts_the_result() {
    let mut session = start();
    let response = session.call(RESOURCES_LIST).await;
    let result = response.result.expect("resources/list answers");
    let resources = result.resources.expect("the listing carries resources");
    assert_eq!(resources.len(), 1);
    assert_eq!(resources[0].uri, "test://resource");
    assert_eq!(resources[0].name, "test-resource");
    assert_eq!(resources[0].mime_type.as_deref(), Some("text/plain"));
    assert_eq!(result.next_cursor.as_deref(), Some("test-cursor"));
    let records = session.records();
    assert_eq!(records[0].kind, OperationKind::ListResources);
    session.close().await;
}

#[tokio::test]
async fn lists_resource_templates_dispatches_and_converts_the_result() {
    let mut session = start();
    let response = session.call(TEMPLATES_LIST).await;
    let result = response.result.expect("resources/templates/list answers");
    let templates = result
        .resource_templates
        .expect("the listing carries resource templates");
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].uri_template, "test://resource/{id}");
    assert_eq!(templates[0].name, "test-template");
    assert_eq!(templates[0].description.as_deref(), Some("test template"));
    let records = session.records();
    assert_eq!(records[0].kind, OperationKind::ListResourceTemplates);
    session.close().await;
}

#[tokio::test]
async fn reads_resources_dispatches_the_parsed_uri_and_converts_contents() {
    let mut session = start();
    let response = session.call(RESOURCES_READ).await;
    let result = response.result.expect("resources/read answers");
    let contents = result.contents.expect("the read carries contents");
    assert_eq!(contents.len(), 1);
    assert_eq!(contents[0].uri, "test://resource");
    assert_eq!(contents[0].text.as_deref(), Some("test resource text"));
    let records = session.records();
    assert_eq!(records[0].kind, OperationKind::ReadResource);
    assert_eq!(records[0].resource_uri.as_deref(), Some("test://resource"));
    session.close().await;
}

#[rstest]
#[case::prompts_list(PROMPTS_LIST)]
#[case::prompts_get(PROMPTS_GET)]
#[case::prompts_get_bad_argument(PROMPTS_GET_BAD_ARGUMENT)]
#[case::resources_list(RESOURCES_LIST)]
#[case::templates_list(TEMPLATES_LIST)]
#[case::resources_read(RESOURCES_READ)]
#[tokio::test]
async fn proxy_mode_rejects_the_prompt_and_resource_methods(#[case] request: &str) {
    let mut session = Session::start(FakeOperations::new(), proxy_context());
    let response = session.call(request).await;
    let error = response.error.expect("proxy mode rejects the operation");
    assert_eq!(error.code, -32601);
    assert_eq!(error.message, "Operation unavailable on /mcp/proxy");
    assert!(session.records().is_empty());
    session.close().await;
}

#[tokio::test]
async fn proxy_mode_still_answers_discover_and_tools() {
    let mut session =
        Session::start_with_policy(FakeOperations::new(), proxy_context(), modern_policy());
    let discover = session.call(DISCOVER).await;
    assert!(discover.result.is_some());
    let tools = session.call(TOOLS_LIST).await;
    let result = tools.result.expect("tools/list answers in proxy mode");
    assert_eq!(result.tools.expect("the tools travel").len(), 2);
    let records = session.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].kind, OperationKind::Discover);
    assert_eq!(records[1].kind, OperationKind::ListTools);
    assert!(records[0].proxy_mode);
    assert!(records[1].proxy_mode);
    session.close().await;
}

#[tokio::test]
async fn lists_tools_maps_http_errors_to_invalid_request() {
    let mut session = start();
    session.set_reply(Reply::Error(http_error(r#"{"error":"test detail"}"#)));
    let response = session.call(TOOLS_LIST).await;
    let error = response.error.expect("the HTTP error becomes an MCP error");
    assert_eq!(error.code, -32600);
    assert_eq!(error.message, "test detail");
    assert!(error.data.is_none());
    session.close().await;
}

#[tokio::test]
async fn lists_tools_returns_no_tools_on_other_failures() {
    let mut session = start();
    session.set_reply(Reply::Error(GatewayError::Other {
        error_type: String::from("test_error"),
        message: String::from("test failure"),
    }));
    let response = session.call(TOOLS_LIST).await;
    let result = response
        .result
        .expect("the failure becomes an empty listing");
    assert!(
        result
            .tools
            .expect("the empty listing carries no tools")
            .is_empty()
    );
    session.close().await;
}

#[tokio::test]
async fn calls_tools_passes_mcp_errors_through() {
    let mut session = start();
    session.set_reply(Reply::Error(GatewayError::Mcp {
        code: -32601,
        message: String::from("test missing"),
    }));
    let response = session.call(TOOLS_CALL).await;
    let failure = response.error.expect("the MCP error passes through");
    assert_eq!(failure.code, -32601);
    assert_eq!(failure.message, "test missing");
    session.close().await;
}

#[tokio::test]
async fn narrows_an_mcp_error_code_outside_i32_to_zero() {
    let mut session = start();
    session.set_reply(Reply::Error(GatewayError::Mcp {
        code: 0x8000_0000_i64,
        message: String::from("test overflow"),
    }));
    let response = session.call(TOOLS_CALL).await;
    let failure = response.error.expect("the MCP error passes through");
    assert_eq!(failure.code, 0);
    assert_eq!(failure.message, "test overflow");
    session.close().await;
}

#[tokio::test]
async fn calls_tools_passes_http_errors_through() {
    let mut session = start();
    session.set_reply(Reply::Error(http_error(r#"{"error":"test detail"}"#)));
    let response = session.call(TOOLS_CALL).await;
    let failure = response.error.expect("the HTTP error passes through");
    assert_eq!(failure.code, 0);
    assert_eq!(failure.message, "500: test detail");
    session.close().await;
}

#[tokio::test]
async fn calls_tools_passes_other_failures_through() {
    let mut session = start();
    session.set_reply(Reply::Error(GatewayError::Other {
        error_type: String::from("test_error"),
        message: String::from("test failure"),
    }));
    let response = session.call(TOOLS_CALL).await;
    let failure = response.error.expect("the other failure passes through");
    assert_eq!(failure.code, 0);
    assert_eq!(failure.message, "test failure");
    session.close().await;
}

#[rstest]
#[case::discover(DISCOVER)]
#[case::tools_list(TOOLS_LIST)]
#[case::prompts_get(PROMPTS_GET)]
#[case::resources_read(RESOURCES_READ)]
#[tokio::test]
async fn passes_mcp_errors_through_for_the_passthrough_methods(#[case] request: &str) {
    let mut session = start_modern();
    session.set_reply(Reply::Error(GatewayError::Mcp {
        code: -32601,
        message: String::from("test missing"),
    }));
    let response = session.call(request).await;
    let error = response.error.expect("the MCP error passes through");
    assert_eq!(error.code, -32601);
    assert_eq!(error.message, "test missing");
    session.close().await;
}

#[tokio::test]
async fn prompt_and_resource_lists_swallow_errors_as_empty_lists() {
    let mut session = start();
    session.set_reply(Reply::Error(GatewayError::Mcp {
        code: -32601,
        message: String::from("test failure"),
    }));
    let prompts = session
        .call(PROMPTS_LIST)
        .await
        .result
        .expect("prompts/list answers");
    assert!(
        prompts
            .prompts
            .expect("the empty listing carries no prompts")
            .is_empty()
    );
    let resources = session
        .call(RESOURCES_LIST)
        .await
        .result
        .expect("resources/list answers");
    assert!(
        resources
            .resources
            .expect("the empty listing carries no resources")
            .is_empty()
    );
    let templates = session
        .call(TEMPLATES_LIST)
        .await
        .result
        .expect("resources/templates/list answers");
    assert!(
        templates
            .resource_templates
            .expect("the empty listing carries no templates")
            .is_empty()
    );
    session.close().await;
}

// LiteLLM logs every swallowed list failure as "Error in <endpoint> endpoint: {err}"
#[rstest]
#[case::prompts(PROMPTS_LIST, "list_prompts")]
#[case::resources(RESOURCES_LIST, "list_resources")]
#[case::templates(TEMPLATES_LIST, "list_resource_templates")]
#[tokio::test]
async fn empty_list_fallbacks_log_the_litellm_endpoint_name(
    #[case] request: &str,
    #[case] endpoint: &str,
) {
    let (logs, _guard) = capture_logs();
    let mut session = start();
    session.set_reply(Reply::Error(GatewayError::Mcp {
        code: -32601,
        message: String::from("test failure"),
    }));
    let response = session.call(request).await;
    response
        .result
        .expect("the failure becomes an empty listing");
    let text = logs.contents();
    assert!(
        text.contains(&format!("Error in {endpoint} endpoint: test failure")),
        "the fallback logs LiteLLM's endpoint name: {text}"
    );
    session.close().await;
}

#[tokio::test]
async fn rejects_a_non_string_prompt_argument_before_dispatch() {
    let mut session = start();
    let response = session.call(PROMPTS_GET_BAD_ARGUMENT).await;
    let error = response.error.expect("the argument type is checked");
    assert_eq!(error.code, -32602);
    assert_eq!(error.message, "Invalid request parameters");
    assert!(session.records().is_empty());
    session.close().await;
}

#[tokio::test]
async fn rejects_a_malformed_resource_uri_before_dispatch() {
    let mut session = start();
    let response = session.call(RESOURCES_READ_BAD_URI).await;
    let error = response.error.expect("the URI is parsed before dispatch");
    assert_eq!(error.code, -32602);
    assert_eq!(error.message, "Invalid resource URI: not a uri");
    assert!(session.records().is_empty());
    session.close().await;
}

#[tokio::test]
async fn answers_another_operations_result_with_internal_error() {
    let mut session = start();
    session.set_reply(Reply::Mismatch);
    let response = session.call(TOOLS_LIST).await;
    let error = response.error.expect("a mismatched result is an error");
    assert_eq!(error.code, -32603);
    assert_eq!(error.message, "Handler returned an invalid result");
    session.close().await;
}

#[tokio::test]
async fn answers_an_unconvertible_result_with_internal_error() {
    let mut session = start();
    session.set_reply(Reply::Unconvertible);
    let response = session.call(PROMPTS_GET).await;
    let error = response.error.expect("an unconvertible result is an error");
    assert_eq!(error.code, -32603);
    assert_eq!(error.message, "Handler returned an invalid result");
    session.close().await;
}

#[tokio::test]
async fn refuses_a_session_revision_outside_the_policy() {
    let policy = GatewayVersionPolicy {
        versions: vec![SpecVersion::Nov2025],
    };
    let mut session =
        Session::start_with_policy(FakeOperations::new(), McpContext::default(), policy);
    let response = session.call(TOOLS_LIST_JUNE).await;
    let error = response
        .error
        .expect("the unconfigured revision is refused");
    assert_eq!(error.code, -32022);
    assert_eq!(error.message, "Unsupported MCP protocol version");
    let data = error
        .data
        .expect("the refusal lists the supported versions");
    assert_eq!(
        serde_json::to_string(&data).expect("the data serializes"),
        r#"{"supported":["2025-11-25"]}"#
    );
    assert!(session.records().is_empty());
    session.close().await;
}

#[tokio::test]
async fn initialize_answers_the_handshake_and_the_session_speaks_it_afterwards() {
    let mut session = start();
    let response = session.call(INITIALIZE_JUNE).await;
    let result = response.result.expect("initialize answers");
    assert_eq!(result.protocol_version.as_deref(), Some("2025-06-18"));
    let server_info = result.server_info.expect("the result names the server");
    assert_eq!(server_info.name, LITELLM_MCP_SERVER_NAME);
    assert_eq!(server_info.version, LITELLM_MCP_SERVER_VERSION);
    assert_eq!(result.instructions, None);
    let capabilities = result
        .capabilities
        .expect("the result advertises capabilities");
    assert_eq!(
        capabilities
            .tools
            .expect("tools are advertised")
            .list_changed,
        Some(false)
    );
    assert_eq!(
        capabilities
            .prompts
            .expect("prompts are advertised")
            .list_changed,
        Some(false)
    );
    let resources = capabilities.resources.expect("resources are advertised");
    assert_eq!(resources.subscribe, Some(false));
    assert_eq!(resources.list_changed, Some(false));
    assert!(session.records().is_empty());
    session.call(TOOLS_LIST).await;
    let records = session.records();
    assert_eq!(records[0].protocol_version.as_deref(), Some("2025-06-18"));
    session.close().await;
}

#[tokio::test]
async fn initialize_answers_the_latest_handshake_for_a_newer_request() {
    let mut session = start();
    let response = session.call(INITIALIZE_JULY).await;
    let result = response.result.expect("initialize answers a newer request");
    assert_eq!(result.protocol_version.as_deref(), Some("2025-11-25"));
    session.close().await;
}

#[tokio::test]
async fn initialize_refuses_a_revision_outside_the_policy() {
    let policy = GatewayVersionPolicy {
        versions: vec![SpecVersion::Nov2025],
    };
    let mut session =
        Session::start_with_policy(FakeOperations::new(), McpContext::default(), policy);
    let response = session.call(INITIALIZE_JUNE).await;
    let error = response
        .error
        .expect("the unconfigured revision is refused");
    assert_eq!(error.code, -32022);
    assert_eq!(error.message, "Unsupported MCP protocol version");
    let data = error
        .data
        .expect("the refusal lists the supported versions");
    assert_eq!(
        serde_json::to_string(&data).expect("the data serializes"),
        r#"{"supported":["2025-11-25"]}"#
    );
    session.close().await;
}

#[tokio::test]
async fn initialize_rejects_a_malformed_progress_token() {
    let mut session = start();
    let response = session.call(INITIALIZE_BAD_TOKEN).await;
    let error = response.error.expect("a float progress token is refused");
    assert_eq!(error.code, -32602);
    assert_eq!(error.message, "Invalid request parameters");
    assert!(session.records().is_empty());
    session.close().await;
}

#[tokio::test]
async fn forwards_progress_from_a_tools_call() {
    let mut session = start();
    session.send(TOOLS_CALL_PROGRESS).await;
    let notification = session.next().await;
    assert_eq!(
        notification.method.as_deref(),
        Some("notifications/progress")
    );
    let params = notification
        .params
        .expect("the notification carries params");
    assert_eq!(
        params.progress_token,
        Some(Json::Text(String::from(PROGRESS_TOKEN)))
    );
    assert_eq!(params.progress, Some(1.0_f64));
    assert_eq!(params.total, Some(2.0_f64));
    let response = session.next().await;
    assert!(response.result.is_some());
    assert!(session.records()[0].has_progress);
    session.close().await;
}

#[tokio::test]
async fn forwards_progress_from_a_modern_tools_call() {
    let mut session = start_modern();
    session.set_reply(Reply::InputRequired);
    session.send(TOOLS_CALL_MODERN).await;
    let notification = session.next().await;
    assert_eq!(
        notification.method.as_deref(),
        Some("notifications/progress")
    );
    let response = session.next().await;
    let result = response.result.expect("the modern call answers");
    assert_eq!(result.result_type.as_deref(), Some("input_required"));
    assert_eq!(result.request_state.as_deref(), Some("test-request-state"));
    let records = session.records();
    assert_eq!(records[0].protocol_version.as_deref(), Some("2026-07-28"));
    assert_eq!(records[0].wire_compat, WireCompat::Modern);
    assert!(records[0].has_progress);
    session.close().await;
}

#[tokio::test]
async fn progress_forwarding_sends_without_a_total() {
    let mut harness = PeerHarness::start();
    let sink = HostProgress {
        peer: harness.peer(),
        token: progress_token(),
    };
    sink.report(3.0_f64, None).await;
    let message = harness.next().await;
    assert_eq!(message.method.as_deref(), Some("notifications/progress"));
    let params = message.params.expect("the notification carries params");
    assert_eq!(params.progress, Some(3.0_f64));
    assert!(params.total.is_none());
    assert_eq!(
        params.progress_token,
        Some(Json::Text(String::from(PROGRESS_TOKEN)))
    );
    harness.close().await;
}

#[tokio::test]
async fn progress_forwarding_swallows_a_failed_send() {
    let mut harness = PeerHarness::start();
    let sink = HostProgress {
        peer: harness.peer(),
        token: progress_token(),
    };
    drop(harness.take_outgoing());
    sink.report(1.0_f64, Some(2.0_f64)).await;
    harness.close().await;
}

// the handler builds this scope from the request's _meta carrier and the MessageTrace B8727 captured
#[tokio::test]
async fn message_scope_installs_the_envelope_carrier_and_restores_it() {
    let harness = PeerHarness::start();
    let mut context = harness.context();
    context.meta.set_traceparent(TRACEPARENT);
    context.meta.set_tracestate(TRACESTATE);
    let expected = span_context();
    context.extensions.insert(MessageTrace {
        context: None,
        transport: Some(McpTransportSpan {
            span: AnchoredSpan {
                context: expected.clone(),
                http_route: Some(String::from("test-route")),
            },
            recording: true,
        }),
        destinations: Some(Vec::new()),
    });
    let mut trace = RequestTraceContext::default();
    let scope = MessageTraceScope::enter(
        &mut trace,
        meta_carrier(Some(&context.meta.0)),
        context.extensions.get::<MessageTrace>(),
    );
    assert_envelope_scope(scope.as_ref(), &expected);
    drop(scope);
    assert!(trace.mcp_carrier.is_none());
    assert!(trace.mcp_transport.is_none());
    assert_eq!(
        trace.root.as_ref().map(|root| root.context.clone()),
        Some(expected)
    );
    harness.close().await;
}

fn assert_envelope_scope(installed: &RequestTraceContext, expected: &SpanContext) {
    let carrier = installed
        .mcp_carrier
        .as_ref()
        .expect("the envelope carrier arrives");
    assert_eq!(
        carrier.get("traceparent").map(String::as_str),
        Some(TRACEPARENT)
    );
    assert_eq!(
        carrier.get("tracestate").map(String::as_str),
        Some(TRACESTATE)
    );
    let transport = installed
        .mcp_transport
        .as_ref()
        .expect("the transport span arrives");
    assert_eq!(transport.span.http_route.as_deref(), Some("test-route"));
    assert_eq!(transport.span.context, expected.clone());
    assert_eq!(
        installed.root.as_ref().map(|root| root.context.clone()),
        Some(expected.clone())
    );
}
