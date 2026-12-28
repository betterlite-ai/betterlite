#![cfg(test)]

use super::{Call, ExecuteToolCall, ExecutionError, RestAccessError, ToolCallFailure, WireCompat};
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use betterlite_server_mcp::mcp::ops_execution::logging::LogError;
use chrono::Utc;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;

#[test]
fn direct_credentials() {
    let now = Utc::now().fixed_offset();
    let token = SecretString::from("mcp-only");
    let headers = BTreeMap::new();
    let oauth = BTreeMap::new();
    let data = Default::default();
    let arguments = Default::default();
    let guardrail = Default::default();
    let call = Call::from(ExecuteToolCall {
        name: "echo",
        arguments: &arguments,
        allowed_servers: &[],
        requested_server_id: "first",
        auth: None,
        mcp_auth_header: Some(&token),
        server_auth_headers: &headers,
        oauth2_headers: Some(&oauth),
        raw_headers: &[],
        client_ip: Some("10.0.0.1"),
        guardrail_context: &guardrail,
        request_data: &data,
        start_time: now,
    });
    assert_eq!(call.name, "echo");
    assert_eq!(call.requested_server_id, Some("first"));
    assert_eq!(call.mcp_auth_header.unwrap().expose_secret(), "mcp-only");
    assert!(std::ptr::eq(call.server_auth_headers.unwrap(), &headers));
    assert!(std::ptr::eq(call.oauth2_headers.unwrap(), &oauth));
    assert!(std::ptr::eq(call.request_data, &data));
    assert!(std::ptr::eq(call.guardrail_context.unwrap(), &guardrail));
    assert_eq!(call.client_ip, Some("10.0.0.1"));
    assert_eq!(call.start_time, now);
    assert_eq!(call.wire_compat, WireCompat::Legacy);
}

#[test]
fn keeps_upstream_auth_and_status() {
    let error = ExecutionError::<RestAccessError>::UpstreamAuth(UpstreamAuthError {
        status_code: 401,
        server_name: "toolsrv".to_owned(),
        www_authenticate: Some("Bearer".to_owned()),
    });
    assert!(
        matches!(ToolCallFailure::from(error),ToolCallFailure::UpstreamAuth(challenge) if challenge.www_authenticate.as_deref()==Some("Bearer"))
    );
    let denial = ExecutionError::<RestAccessError>::mismatch("toolsrv", "other", "echo");
    let expected = denial.http_response().unwrap();
    assert!(
        matches!(ToolCallFailure::from(denial),ToolCallFailure::Http {status,detail,..} if status==expected.status && detail==expected.detail)
    );
    let cancelled = ExecutionError::<RestAccessError>::Cancelled;
    let cause = ToolCallFailure::from(cancelled).call_failure();
    assert_eq!(
        cause.error_type,
        ToolCallFailure::from_log(LogError::Cancelled)
            .call_failure()
            .error_type
    );
}
