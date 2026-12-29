#![cfg(test)]

use std::sync::PoisonError;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_user_credentials::types::CredentialError;
use betterlite_mcp::client::tools::result::{InputRequiredResult, ToolCallResult};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use chrono::Utc;
use secrecy::SecretString;

use super::support::{
    Harness, arguments_fixture, auth_fixture, complete_result, error_result, hook_error_fixture,
    plain_result, request_data_fixture, server_fixture,
};
use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_auth::byok::ByokError;
use crate::mcp::ops_execution::call::{CallDispatch as _, CallToolRequest};
use crate::mcp::ops_execution::error::ExecutionError;
use crate::mcp::ops_execution::logging::{LogError, MCP_CALL_TOOL_ROUTE};
use crate::mcp::ops_execution::managed::ManagedError;
use crate::mcp::ops_execution::types::RequestData;

static EMPTY_RAW: [(String, SecretString); 0] = [];

fn srv() -> MCPServer {
    server_fixture(r#"{"server_id":"srv-1","name":"srv","transport":"http"}"#)
}

fn request<'call>(
    name: &'call str,
    arguments: Option<&'call ToolArguments>,
    allowed: &'call [MCPServer],
    auth: Option<&'call UserAPIKeyAuth>,
    request_data: &'call RequestData,
) -> CallToolRequest<'call> {
    CallToolRequest {
        name,
        arguments,
        allowed_servers: allowed,
        requested_server_id: None,
        auth,
        mcp_auth_header: None,
        server_auth_headers: None,
        oauth2_headers: None,
        raw_headers: &EMPTY_RAW,
        client_ip: None,
        root_path: "/",
        scalar_root_path: "/",
        guardrail_context: None,
        request_data,
        wire_compat: WireCompat::Legacy,
        start_time: Utc::now().fixed_offset(),
    }
}

#[tokio::test]
async fn success_is_logged_once() {
    let harness = Harness::new(vec![srv()]);
    let arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let data = request_data_fixture("{}");
    let engine = harness.operations();
    let result = engine
        .call_mcp_tool(request("srv-read", Some(&arguments), &allowed, None, &data))
        .await
        .expect("the call completes");
    assert_eq!(result, complete_result(plain_result("managed")));
    assert_eq!(harness.log.record_count(), 1_usize);
    assert_eq!(harness.log.success_records(), vec![plain_result("managed")]);
}

#[tokio::test]
async fn input_required_suppresses_the_success_row() {
    let harness = Harness::new(vec![srv()]);
    harness
        .managed
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Ok(ToolCallResult::InputRequired(InputRequiredResult {
        input_requests: None,
        request_state: None,
        result_type: "input_required".to_owned(),
        meta: None,
    })));
    let arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let data = request_data_fixture("{}");
    let engine = harness.operations();
    let result = engine
        .call_mcp_tool(request("srv-read", Some(&arguments), &allowed, None, &data))
        .await
        .expect("the interim result returns");
    assert!(matches!(result, ToolCallResult::InputRequired(_)));
    assert_eq!(harness.log.suppresses(), 1_usize);
    assert_eq!(harness.log.record_count(), 0_usize);
}

#[tokio::test]
async fn failure_row_and_failure_hook_on_error() {
    let harness = Harness::new(vec![srv()]);
    harness
        .managed
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Err(ManagedError::Failed("upstream broke".to_owned())));
    let arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let auth = auth_fixture(r#"{"user_id":"u1"}"#);
    let data = request_data_fixture("{}");
    let engine = harness.operations();
    let error = engine
        .call_mcp_tool(request(
            "srv-read",
            Some(&arguments),
            &allowed,
            Some(&auth),
            &data,
        ))
        .await
        .expect_err("the manager failure propagates");
    assert!(matches!(error, ExecutionError::Internal { .. }));
    let failures = harness.log.failure_records();
    assert_eq!(failures.len(), 1_usize);
    assert_eq!(failures[0].error_type, "MCPError");
    assert_eq!(failures[0].message, "upstream broke");
    let hooks = harness.log.post_failures();
    assert_eq!(hooks.len(), 1_usize);
    assert_eq!(hooks[0].route, MCP_CALL_TOOL_ROUTE);
    assert_eq!(hooks[0].request_data, RequestData::new());
}

#[tokio::test]
async fn byok_store_failure_keeps_credential_error_in_log() {
    let harness = Harness::new(vec![srv()]);
    let allowed = [srv()];
    let data = RequestData::new();
    let call = request("srv-read", Some(&data), &allowed, None, &data);
    let cause = CredentialError::SealedNotText;
    let message = cause.to_string();
    let failure = ExecutionError::from_byok(&ByokError::Store(cause));
    harness.operations().fire_failure(&call, &failure).await;
    let records = harness.log.failure_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].error_type, "CredentialError");
    assert_eq!(records[0].message, message);
}

#[tokio::test]
async fn upstream_auth_skips_the_failure_hook() {
    let harness = Harness::new(vec![srv()]);
    harness
        .managed
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Err(ManagedError::UpstreamAuth(
        super::support::upstream_auth_fixture(401),
    )));
    let arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let auth = auth_fixture(r#"{"user_id":"u1"}"#);
    let data = request_data_fixture("{}");
    let engine = harness.operations();
    engine
        .call_mcp_tool(request(
            "srv-read",
            Some(&arguments),
            &allowed,
            Some(&auth),
            &data,
        ))
        .await
        .expect_err("the upstream auth failure propagates");
    let failures = harness.log.failure_records();
    assert_eq!(failures.len(), 1_usize);
    assert_eq!(failures[0].error_type, "MCPUpstreamAuthError");
    assert!(harness.log.post_failures().is_empty());
}

#[tokio::test]
async fn server_unavailable_uses_the_http_exception_type() {
    let harness = Harness::new(Vec::new());
    harness
        .local
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .exposes = vec!["read".to_owned()];
    let arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let auth = auth_fixture(r#"{"user_id":"u1"}"#);
    let data = request_data_fixture("{}");
    let engine = harness.operations();
    engine
        .call_mcp_tool(request(
            "read",
            Some(&arguments),
            &allowed,
            Some(&auth),
            &data,
        ))
        .await
        .expect_err("the local tool has no server");
    let failures = harness.log.failure_records();
    assert_eq!(failures.len(), 1_usize);
    assert_eq!(failures[0].error_type, "HTTPException");
    assert_eq!(harness.log.post_failures().len(), 1_usize);
}

#[tokio::test]
async fn missing_arguments_is_400_and_logs_a_failure_row() {
    let harness = Harness::new(vec![srv()]);
    let allowed = [srv()];
    let data = request_data_fixture("{}");
    let engine = harness.operations();
    let error = engine
        .call_mcp_tool(request("srv-read", None, &allowed, None, &data))
        .await
        .expect_err("the arguments are required");
    let response = error.http_response().expect("a 400 response");
    assert_eq!(response.status, 400_u16);
    assert_eq!(
        response.detail,
        super::support::json_fixture("\"Request arguments are required\"")
    );
    let failures = harness.log.failure_records();
    assert_eq!(failures.len(), 1_usize);
    assert_eq!(failures[0].error_type, "HTTPException");
    assert_eq!(failures[0].message, "Request arguments are required");
    assert!(harness.log.post_failures().is_empty());
}

#[tokio::test]
async fn empty_allowed_servers_is_403_and_logs_a_failure_row() {
    let harness = Harness::new(vec![srv()]);
    let arguments = arguments_fixture("{}");
    let allowed: [MCPServer; 0] = [];
    let data = request_data_fixture("{}");
    let auth = auth_fixture(r#"{"user_id":"u1"}"#);
    let engine = harness.operations();
    let error = engine
        .call_mcp_tool(request(
            "srv-read",
            Some(&arguments),
            &allowed,
            Some(&auth),
            &data,
        ))
        .await
        .expect_err("no server is allowed");
    let response = error.http_response().expect("a 403 response");
    assert_eq!(response.status, 403_u16);
    let failures = harness.log.failure_records();
    assert_eq!(failures.len(), 1_usize);
    assert_eq!(failures[0].error_type, "HTTPException");
    assert_eq!(failures[0].message, "User not allowed to call this tool.");
    let hooks = harness.log.post_failures();
    assert_eq!(hooks.len(), 1_usize);
    assert_eq!(hooks[0].error_type, "HTTPException");
    assert_eq!(hooks[0].route, MCP_CALL_TOOL_ROUTE);
}

#[tokio::test]
async fn log_record_failure_keeps_the_result() {
    let harness = Harness::new(vec![srv()]);
    harness
        .log
        .fail_records(LogError::Failed("disk full".to_owned()));
    let arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let data = request_data_fixture("{}");
    let engine = harness.operations();
    let result = engine
        .call_mcp_tool(request("srv-read", Some(&arguments), &allowed, None, &data))
        .await
        .expect("a logging failure does not change the result");
    assert_eq!(result, complete_result(plain_result("managed")));
    assert_eq!(harness.log.record_count(), 1_usize);
}

#[tokio::test]
async fn guardrail_rewrite_runs_before_logging() {
    let harness = Harness::new(vec![srv()]);
    harness.log.set_rewrite(Ok(plain_result("rewritten")));
    let arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let data = request_data_fixture("{}");
    let engine = harness.operations();
    let result = engine
        .call_mcp_tool(request("srv-read", Some(&arguments), &allowed, None, &data))
        .await
        .expect("the rewritten result returns");
    assert_eq!(result, complete_result(plain_result("rewritten")));
    assert_eq!(
        harness.log.success_records(),
        vec![plain_result("rewritten")]
    );
}

#[tokio::test]
async fn rewrite_guardrail_error_propagates() {
    let harness = Harness::new(vec![srv()]);
    harness
        .log
        .set_rewrite(Err(LogError::Guardrail(hook_error_fixture(400, "blocked"))));
    let arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let data = request_data_fixture("{}");
    let engine = harness.operations();
    let error = engine
        .call_mcp_tool(request("srv-read", Some(&arguments), &allowed, None, &data))
        .await
        .expect_err("the logging guardrail rejects the result");
    assert!(matches!(error, ExecutionError::Guardrail(_)));
    assert_eq!(harness.log.record_count(), 0_usize);
}

#[tokio::test]
async fn rewrite_failure_keeps_the_original_result() {
    let harness = Harness::new(vec![srv()]);
    harness
        .log
        .set_rewrite(Err(LogError::Failed("hook broke".to_owned())));
    let arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let data = request_data_fixture("{}");
    let engine = harness.operations();
    let result = engine
        .call_mcp_tool(request("srv-read", Some(&arguments), &allowed, None, &data))
        .await
        .expect("a failed rewrite keeps the original result");
    assert_eq!(result, complete_result(plain_result("managed")));
    assert_eq!(harness.log.success_records(), vec![plain_result("managed")]);
}

#[tokio::test]
async fn is_error_result_becomes_a_failure_row() {
    let harness = Harness::new(vec![srv()]);
    harness
        .managed
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Ok(complete_result(error_result("boom"))));
    let arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let auth = auth_fixture(r#"{"user_id":"u1"}"#);
    let data = request_data_fixture(
        r#"{"name":"read","raw_headers":{"authorization":"secret"},"mcp_auth_header":"secret"}"#,
    );
    let engine = harness.operations();
    let result = engine
        .call_mcp_tool(request(
            "srv-read",
            Some(&arguments),
            &allowed,
            Some(&auth),
            &data,
        ))
        .await
        .expect("the tool error result returns to the caller");
    assert_eq!(result, complete_result(error_result("boom")));
    assert_eq!(harness.log.suppresses(), 1_usize);
    let failures = harness.log.failure_records();
    assert_eq!(failures.len(), 1_usize);
    assert_eq!(failures[0].error_type, "MCPToolResultError");
    assert_eq!(failures[0].message, "boom");
    let hooks = harness.log.post_failures();
    assert_eq!(hooks.len(), 1_usize);
    assert_eq!(hooks[0].route, MCP_CALL_TOOL_ROUTE);
    let keys: Vec<&str> = hooks[0].request_data.keys().map(String::as_str).collect();
    assert_eq!(keys, ["name"]);
}

#[tokio::test]
async fn is_error_result_without_text_uses_the_fallback() {
    let harness = Harness::new(vec![srv()]);
    harness
        .managed
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Ok(complete_result(error_result(""))));
    let arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let data = request_data_fixture("{}");
    let engine = harness.operations();
    engine
        .call_mcp_tool(request("srv-read", Some(&arguments), &allowed, None, &data))
        .await
        .expect("the tool error result returns to the caller");
    let failures = harness.log.failure_records();
    assert_eq!(failures.len(), 1_usize);
    assert_eq!(failures[0].message, "MCP tool call returned isError=true");
}

#[tokio::test]
async fn failure_hook_is_skipped_without_auth() {
    let harness = Harness::new(vec![srv()]);
    harness
        .managed
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Err(ManagedError::Failed("upstream broke".to_owned())));
    let arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let data = request_data_fixture("{}");
    let engine = harness.operations();
    engine
        .call_mcp_tool(request("srv-read", Some(&arguments), &allowed, None, &data))
        .await
        .expect_err("the manager failure propagates");
    assert_eq!(harness.log.failure_records().len(), 1_usize);
    assert!(harness.log.post_failures().is_empty());
}
