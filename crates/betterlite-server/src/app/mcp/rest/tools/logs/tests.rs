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
    let log = ports.call_log(log_state(), &data);
    assert_eq!(log.logging().call_details(), Some(&data));
    assert_eq!(
        ports.failure_log(&data).logging().call_details(),
        Some(&data)
    );
}
