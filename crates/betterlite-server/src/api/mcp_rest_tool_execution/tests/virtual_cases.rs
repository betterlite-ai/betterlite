use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::mcp_rest_tools::reply::ToolListReply;
use crate::mcp::tool_search::{
    AGENT_SEARCH_TOOL_NAME, MCP_TOOL_CALL_TOOL_NAME, MCP_TOOL_SEARCH_TOOL_NAME,
    SKILL_SEARCH_TOOL_NAME,
};
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;

use super::super::ToolCallState;
use super::super::failure::ToolCallFailure;
use super::super::virtual_tool::is_virtual_tool;
use super::support::{
    CallSpec, FakeDeps, FakeLogs, FakePreCall, ResultReply, assert_caller_headers, decode,
    detail_text, detail_value, error_result, plain_search_auth, respond, search_auth, state,
    state_with, text_of, text_result, upstream_auth_error, user_auth,
};

fn call_body(name: &str, arguments: &str) -> String {
    format!(r#"{{"name":"{name}","arguments":{arguments}}}"#)
}

#[test]
fn virtual_tool_detection_covers_the_four_dispatch_names() {
    assert!(is_virtual_tool(AGENT_SEARCH_TOOL_NAME));
    assert!(is_virtual_tool(SKILL_SEARCH_TOOL_NAME));
    assert!(is_virtual_tool(MCP_TOOL_SEARCH_TOOL_NAME));
    assert!(is_virtual_tool(MCP_TOOL_CALL_TOOL_NAME));
    assert!(!is_virtual_tool("echo"));
}

async fn assert_tool_search_forbidden(
    state: &ToolCallState<FakeDeps, FakeLogs>,
    auth: &UserAPIKeyAuth,
    name: &str,
) {
    let reply = respond(state, auth, CallSpec::json(&call_body(name, "{}"))).await;
    assert_eq!(reply.status, 403, "{name}");
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "forbidden");
    assert_eq!(
        text_of(&detail, "message"),
        format!("{name} requires mcp_tool_search_enabled on the key")
    );
}

#[tokio::test]
async fn virtual_tools_require_the_tool_search_permission() {
    let state = state(FakeDeps::default(), FakeLogs::default(), Vec::new());
    assert_tool_search_forbidden(&state, &plain_search_auth(), AGENT_SEARCH_TOOL_NAME).await;
    assert_tool_search_forbidden(&state, &plain_search_auth(), SKILL_SEARCH_TOOL_NAME).await;
    assert_tool_search_forbidden(&state, &plain_search_auth(), MCP_TOOL_SEARCH_TOOL_NAME).await;
    assert_tool_search_forbidden(&state, &plain_search_auth(), MCP_TOOL_CALL_TOOL_NAME).await;
    assert_tool_search_forbidden(&state, &user_auth(), AGENT_SEARCH_TOOL_NAME).await;
    assert!(state.ports.searched.lock().expect("searched").is_empty());
    assert!(
        state
            .ports
            .virtual_calls
            .lock()
            .expect("virtual calls")
            .is_empty()
    );
    assert!(state.logs.events().is_empty());
}

#[tokio::test]
async fn agent_search_dispatches_the_query_and_top_k() {
    let state = state(FakeDeps::default(), FakeLogs::default(), Vec::new());
    let reply = respond(
        &state,
        &search_auth(),
        CallSpec::json(&call_body(
            AGENT_SEARCH_TOOL_NAME,
            r#"{"query":"find agents","top_k":3}"#,
        ))
        .header("authorization", "Bearer caller")
        .header("x-mcp-auth", "token")
        .peer("198.51.100.7"),
    )
    .await;
    assert_eq!(reply.status, 200);
    let result: CallToolResult = decode(&reply);
    assert_eq!(result, text_result("ok"));

    let searched_calls = state.ports.searched.lock().expect("searched");
    assert_eq!(searched_calls.len(), 1);
    let searched = &searched_calls[0];
    assert_eq!(searched.tool_name, AGENT_SEARCH_TOOL_NAME);
    assert_eq!(searched.query, "find agents");
    assert!(matches!(searched.top_k.as_ref(), Some(Json::Number(_))));
    assert_eq!(searched.client_ip.as_deref(), Some("198.51.100.7"));
    assert_caller_headers(&searched.headers);
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(searched_calls);
    assert!(state.logs.events().is_empty());
    assert!(state.logs.call_data.lock().expect("call data").is_empty());
}

#[tokio::test]
async fn skill_and_tool_search_dispatch_by_name_with_an_empty_query() {
    let state = state(FakeDeps::default(), FakeLogs::default(), Vec::new());
    let skill = respond(
        &state,
        &search_auth(),
        CallSpec::json(&call_body(SKILL_SEARCH_TOOL_NAME, "{}")),
    )
    .await;
    assert_eq!(skill.status, 200);
    let tool = respond(
        &state,
        &search_auth(),
        CallSpec::json(&call_body(MCP_TOOL_SEARCH_TOOL_NAME, "{}")),
    )
    .await;
    assert_eq!(tool.status, 200);
    let searched = state.ports.searched.lock().expect("searched");
    assert_eq!(searched.len(), 2);
    assert_eq!(searched[0].tool_name, SKILL_SEARCH_TOOL_NAME);
    assert_eq!(searched[0].query, "");
    assert_eq!(searched[0].top_k, None);
    assert_eq!(searched[1].tool_name, MCP_TOOL_SEARCH_TOOL_NAME);
}

#[tokio::test]
async fn virtual_search_reports_a_port_failure() {
    let ports = FakeDeps {
        search: ResultReply::Fail(ToolCallFailure::Http {
            status: 502,
            detail: JsonValue::String("upstream".to_owned()),
            headers: BTreeMap::new(),
        }),
        // ast-grep-ignore: no-default-struct-update - the fixture fails only the search call
        ..FakeDeps::default()
    };
    let state = state(ports, FakeLogs::default(), Vec::new());
    let reply = respond(
        &state,
        &search_auth(),
        CallSpec::json(&call_body(AGENT_SEARCH_TOOL_NAME, r#"{"query":"x"}"#)),
    )
    .await;
    assert_eq!(reply.status, 502);
    assert_eq!(detail_text(&reply), "upstream");
    assert!(state.logs.events().is_empty());
}

#[tokio::test]
async fn virtual_search_rejects_a_non_string_query() {
    let state = state(FakeDeps::default(), FakeLogs::default(), Vec::new());
    let reply = respond(
        &state,
        &search_auth(),
        CallSpec::json(&call_body(AGENT_SEARCH_TOOL_NAME, r#"{"query":5}"#)),
    )
    .await;
    assert_eq!(reply.status, 400);
    assert_eq!(
        detail_text(&reply),
        "the request field 'query' must be a string"
    );
    assert!(state.ports.searched.lock().expect("searched").is_empty());
}

async fn run_mcp_tool_call(
    ports: FakeDeps,
    pre_call: Arc<FakePreCall>,
    spec: CallSpec,
) -> (ToolListReply, ToolCallState<FakeDeps, FakeLogs>) {
    let state = state_with(ports, FakeLogs::default(), Vec::new(), pre_call);
    let reply = respond(&state, &search_auth(), spec).await;
    (reply, state)
}

async fn run_tool_call_success() -> (
    ToolListReply,
    ToolCallState<FakeDeps, FakeLogs>,
    Arc<FakePreCall>,
) {
    let pre_call = FakePreCall::passing();
    let spec = CallSpec::json(
        r#"{"name":"mcp_tool_call","arguments":{"tool_name":"echo","arguments":{"a":1}},"metadata":{"trace":"t1"}}"#,
    )
    .header("authorization", "Bearer caller")
    .peer("198.51.100.7");
    let (reply, state) = run_mcp_tool_call(FakeDeps::default(), Arc::clone(&pre_call), spec).await;
    (reply, state, pre_call)
}

#[tokio::test]
async fn mcp_tool_call_runs_pre_call_without_skipping_guardrails() {
    let (reply, _state, pre_call) = run_tool_call_success().await;
    assert_eq!(reply.status, 200);
    let result: CallToolResult = decode(&reply);
    assert_eq!(result, text_result("ok"));
    let calls = pre_call.calls();
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].skip_guardrails);
    assert_eq!(calls[0].route_type, RouteType::CallMcpTool);
    assert_eq!(
        calls[0].data.get("name"),
        Some(&JsonValue::String("mcp_tool_call".to_owned()))
    );
    assert_eq!(calls[0].data.get("model"), None);
    let metadata = calls[0]
        .data
        .get("metadata")
        .and_then(JsonValue::as_object)
        .expect("metadata");
    assert_eq!(
        metadata.get("trace"),
        Some(&JsonValue::String("t1".to_owned()))
    );
    assert_eq!(metadata.get("model_group"), None);
}

#[tokio::test]
async fn mcp_tool_call_dispatches_the_inner_call_with_the_caller_context() {
    let (_reply, state, _pre_call) = run_tool_call_success().await;
    let virtuals = state.ports.virtual_calls.lock().expect("virtual calls");
    assert_eq!(virtuals.len(), 1);
    let record = &virtuals[0];
    assert_eq!(record.tool_name, "echo");
    assert!(matches!(record.arguments.get("a"), Some(Json::Number(_))));
    assert_eq!(record.client_ip.as_deref(), Some("198.51.100.7"));
    assert_eq!(
        record.headers.oauth2_headers,
        Some(BTreeMap::from([(
            "Authorization".to_owned(),
            "Bearer caller".to_owned()
        )]))
    );
    assert_eq!(
        record.request_data.get("name"),
        Some(&Json::Text("mcp_tool_call".to_owned()))
    );
    assert!(record.logging);
    drop(virtuals);
    assert_eq!(state.logs.events(), vec!["call:hook", "call:success"]);
    assert!(state.logs.stamps().is_empty());
}

#[tokio::test]
async fn mcp_tool_call_runs_without_a_server_id() {
    let state = state(FakeDeps::default(), FakeLogs::default(), Vec::new());
    let reply = respond(
        &state,
        &search_auth(),
        CallSpec::json(&call_body(
            MCP_TOOL_CALL_TOOL_NAME,
            r#"{"tool_name":"echo"}"#,
        )),
    )
    .await;
    assert_eq!(reply.status, 200);
    let virtuals = state.ports.virtual_calls.lock().expect("virtual calls");
    assert_eq!(virtuals.len(), 1);
    assert_eq!(virtuals[0].tool_name, "echo");
    assert!(virtuals[0].arguments.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(virtuals);
}

async fn run_failed_tool_call() -> (ToolListReply, ToolCallState<FakeDeps, FakeLogs>) {
    run_mcp_tool_call(
        FakeDeps::default(),
        FakePreCall::failing(PreCallFailure::Http {
            status: 401,
            detail: JsonValue::String("bad key".to_owned()),
        }),
        CallSpec::json(&call_body(
            MCP_TOOL_CALL_TOOL_NAME,
            r#"{"tool_name":"echo"}"#,
        )),
    )
    .await
}

#[tokio::test]
async fn mcp_tool_call_pre_call_failure_uses_the_input_data_for_the_failure_row() {
    let (reply, state) = run_failed_tool_call().await;
    assert_eq!(reply.status, 401);
    assert_eq!(detail_text(&reply), "bad key");
    assert!(
        state
            .ports
            .virtual_calls
            .lock()
            .expect("virtual calls")
            .is_empty()
    );
    let failure_data = state.logs.failure_log_data.lock().expect("failure data");
    assert_eq!(
        failure_data[0].get("name"),
        Some(&Json::Text("mcp_tool_call".to_owned()))
    );
}

#[tokio::test]
async fn mcp_tool_call_pre_call_failure_writes_the_failure_row_once() {
    let (_reply, state) = run_failed_tool_call().await;
    assert_eq!(
        state.logs.events(),
        vec![
            "failure:failure:HTTPException",
            "failure:post_call_failure:/mcp/call_tool",
        ]
    );
}

#[tokio::test]
async fn mcp_tool_call_inner_failure_logs_with_sanitized_data() {
    let ports = FakeDeps {
        virtual_call: ResultReply::Fail(ToolCallFailure::Http {
            status: 400,
            detail: JsonValue::String("inner no".to_owned()),
            headers: BTreeMap::new(),
        }),
        // ast-grep-ignore: no-default-struct-update - the fixture fails only the virtual call
        ..FakeDeps::default()
    };
    let state = state(ports, FakeLogs::default(), Vec::new());
    let reply = respond(
        &state,
        &search_auth(),
        CallSpec::json(
            r#"{"name":"mcp_tool_call","arguments":{"tool_name":"echo"},"mcp_auth_header":"client-secret","user_api_key_auth":{"user_id":"mallory"}}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, 400);
    assert_eq!(detail_text(&reply), "inner no");
    assert_eq!(
        state.logs.events(),
        vec![
            "call:failure:HTTPException",
            "call:post_call_failure:/mcp/call_tool",
        ]
    );
    let hook_data = state
        .logs
        .failure_hook_data
        .lock()
        .expect("hook data")
        .first()
        .cloned()
        .expect("a hook call");
    assert!(!hook_data.contains_key("mcp_auth_header"));
    assert!(!hook_data.contains_key("user_api_key_auth"));
    assert!(hook_data.contains_key("name"));
}

#[tokio::test]
async fn mcp_tool_call_upstream_auth_relays_the_original_path() {
    let ports = FakeDeps {
        virtual_call: ResultReply::Fail(ToolCallFailure::UpstreamAuth(upstream_auth_error(
            401, None, "alpha",
        ))),
        // ast-grep-ignore: no-default-struct-update - the fixture fails only the virtual call
        ..FakeDeps::default()
    };
    let state = state(ports, FakeLogs::default(), Vec::new());
    let reply = respond(
        &state,
        &search_auth(),
        CallSpec::json(&call_body(
            MCP_TOOL_CALL_TOOL_NAME,
            r#"{"tool_name":"echo"}"#,
        ))
        .base_url("http://proxy:4000")
        .original_path("/alpha/mcp"),
    )
    .await;
    assert_eq!(reply.status, 401);
    assert_eq!(
        reply.headers.get("www-authenticate").map(String::as_str),
        Some(
            "Bearer resource_metadata=\"http://proxy:4000/.well-known/oauth-protected-resource/alpha/mcp\""
        )
    );
    assert_eq!(
        state.logs.events(),
        vec!["call:failure:MCPUpstreamAuthError"]
    );
}

async fn run_replaced_body_call() -> (ToolListReply, ToolCallState<FakeDeps, FakeLogs>) {
    let replaced: JsonMap = serde_json::from_str(
        r#"{"name":"mcp_tool_call","arguments":{"tool_name":"echo"},"trace_id":"replaced"}"#,
    )
    .expect("replacement");
    let ports = FakeDeps {
        virtual_call: ResultReply::Complete(error_result("inner failed")),
        // ast-grep-ignore: no-default-struct-update - the fixture completes only the virtual call
        ..FakeDeps::default()
    };
    let spec = CallSpec::json(
        r#"{"name":"mcp_tool_call","arguments":{"tool_name":"echo"},"metadata":{"trace":"t1"}}"#,
    )
    .header("x-mcp-auth", "client-secret");
    run_mcp_tool_call(ports, FakePreCall::replacing(replaced), spec).await
}

#[tokio::test]
async fn mcp_tool_call_success_logging_uses_the_original_body() {
    let (reply, state) = run_replaced_body_call().await;
    assert_eq!(reply.status, 200);
    let result: CallToolResult = decode(&reply);
    assert_eq!(result, error_result("inner failed"));
    let hook_data = state
        .logs
        .failure_hook_data
        .lock()
        .expect("hook data")
        .first()
        .cloned()
        .expect("a hook call");
    assert!(hook_data.contains_key("metadata"));
    assert!(!hook_data.contains_key("trace_id"));
}

#[tokio::test]
async fn mcp_tool_call_result_error_fires_its_hooks() {
    let (_reply, state) = run_replaced_body_call().await;
    assert_eq!(
        state.logs.events(),
        vec![
            "call:hook",
            "call:suppress",
            "call:failure:MCPToolResultError",
            "call:post_call_failure:/mcp/call_tool",
        ]
    );
}

#[tokio::test]
async fn mcp_tool_call_rejects_a_non_string_inner_tool_name() {
    let state = state(FakeDeps::default(), FakeLogs::default(), Vec::new());
    let reply = respond(
        &state,
        &search_auth(),
        CallSpec::json(&call_body(MCP_TOOL_CALL_TOOL_NAME, r#"{"tool_name":5}"#)),
    )
    .await;
    assert_eq!(reply.status, 400);
    assert_eq!(
        detail_text(&reply),
        "the request field 'tool_name' must be a string"
    );
    assert!(
        state
            .ports
            .virtual_calls
            .lock()
            .expect("virtual calls")
            .is_empty()
    );
}

#[tokio::test]
async fn mcp_tool_call_rejects_non_object_inner_arguments() {
    let state = state(FakeDeps::default(), FakeLogs::default(), Vec::new());
    let reply = respond(
        &state,
        &search_auth(),
        CallSpec::json(&call_body(MCP_TOOL_CALL_TOOL_NAME, r#"{"arguments":"no"}"#)),
    )
    .await;
    assert_eq!(reply.status, 400);
    assert_eq!(
        detail_text(&reply),
        "the request field 'arguments' must be a JSON object"
    );
}
