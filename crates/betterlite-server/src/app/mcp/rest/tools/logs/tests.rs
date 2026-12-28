#![cfg(test)]

use super::{CallLog as _, Log, ToolCallLog as _, ToolCallLogs as _, ToolCallMetadata};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::mcp::rest::tools::tests::ports;
use betterlite_logging::logging_state::{LoggingState, events::LoggingEvent};
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::ops_execution::logging::CallRecord;
use betterlite_server_mcp::mcp::ops_execution::types::{CallFailure, RequestData};
use chrono::Utc;
use std::sync::{Arc, Mutex};

fn log_state() -> LoggingState {
    let handle = logging(0.0);
    Arc::into_inner(handle.state).unwrap().into_inner().unwrap()
}

#[tokio::test]
async fn metadata_and_error_result() {
    let ports = ports();
    let log = Log {
        server: Arc::clone(&ports.state),
        pending: Mutex::new(Some(log_state())),
        data: RequestData::new(),
        failed: Default::default(),
    };
    let metadata = ToolCallMetadata {
        name: "echo".to_owned(),
        mcp_server_name: "toolsrv".to_owned(),
    };
    log.stamp_tool_metadata(&metadata);
    let at = Utc::now().fixed_offset();
    let result: CallToolResult = serde_json::from_str(r#"{"content":[{"type":"text","text":"failure"}],"isError":true,"structuredContent":{"code":3},"_meta":{"id":"a"}}"#).unwrap();
    let echoed = log
        .logging()
        .post_mcp_tool_call_hook(result.clone(), at, at)
        .await
        .unwrap();
    assert_eq!(echoed, result);
    log.suppress_completed_success();
    {
        let pending = log.pending.lock().unwrap();
        let details = &pending.as_ref().unwrap().model_call_details;
        assert_eq!(
            details.get("mcp_tool_call_metadata"),
            Some(&serde_json::from_str(r#"{"name":"echo","mcp_server_name":"toolsrv"}"#).unwrap())
        );
        assert_eq!(
            details.get(LoggingEvent::SyncSuccess.key()),
            Some(&Json::Bool(true))
        );
        assert_eq!(
            details.get(LoggingEvent::AsyncSuccess.key()),
            Some(&Json::Bool(true))
        );
    }
    let failure = CallFailure::new("MCPToolResultError", "failure", "");
    log.record(CallRecord::Failure(&failure), at, at)
        .await
        .unwrap();
    assert!(log.failed.get().is_some());
}

#[tokio::test]
async fn keeps_call_data() {
    let ports = ports();
    let data: RequestData = serde_json::from_str(r#"{"name":"echo"}"#).unwrap();
    let with_secrets: RequestData = serde_json::from_str(r#"{"name":"echo","raw_headers":{"Authorization":"secret"},"mcp_auth_header":"token","mcp_server_auth_headers":{"srv":"secret"}}"#).unwrap();
    let log = ports.call_log(log_state(), &with_secrets);
    assert_eq!(log.logging().call_details(), Some(&data));
    assert_eq!(
        ports.failure_log(&with_secrets).logging().call_details(),
        Some(&data)
    );
}

use crate::management_effects::wrapper::default_management_auth;
use crate::proxy_logging::{state::callbacks::install_hooks_service, testing::RecordingProxyHooks};

#[tokio::test]
async fn forwards_failure_to_proxy() {
    let ports = ports();
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &ports.state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let data = RequestData::new();
    let failure = CallFailure::new("MCPToolCallError", "failed", "");
    let caller = default_management_auth(None).unwrap();
    let route = "/mcp-rest/tools/call";
    let log = ports.failure_log(&data);
    log.logging()
        .post_call_failure(&failure, &data, &caller, route)
        .await
        .unwrap();
    assert_eq!(hooks.calls().failures, 1);
    let received = hooks.handed_failures();
    let event = received.first().unwrap();
    assert_eq!(event.route.as_deref(), Some(route));
    assert_eq!(event.request_route.as_deref(), Some(route));
    assert!(hooks.failure_logging().is_empty());
}
