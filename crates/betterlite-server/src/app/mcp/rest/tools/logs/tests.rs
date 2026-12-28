#![cfg(test)]

use super::{CallLog as _, Log, ToolCallLog as _, ToolCallLogs as _, ToolCallMetadata};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::mcp::rest::tools::tests::ports;
use betterlite_logging::logging_state::events::LoggingEvent;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::ops_execution::logging::CallRecord;
use betterlite_server_mcp::mcp::ops_execution::types::{CallFailure, RequestData};
use chrono::Utc;
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn metadata_and_error_result() {
    let ports = ports();
    let state = Arc::into_inner(logging(0.0).state)
        .unwrap()
        .into_inner()
        .unwrap();
    let log = Log {
        server: Arc::clone(&ports.state),
        pending: Mutex::new(Some(state)),
        data: RequestData::new(),
        failed: Default::default(),
    };
    let metadata = ToolCallMetadata {
        name: "echo".to_owned(),
        mcp_server_name: "toolsrv".to_owned(),
    };
    log.stamp_tool_metadata(&metadata);
    let at = Utc::now().fixed_offset();
    let result:CallToolResult=serde_json::from_str(r#"{"content":[{"type":"text","text":"failure"}],"isError":true,"structuredContent":{"code":3},"_meta":{"id":"a"}}"#).unwrap();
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
        for event in [LoggingEvent::SyncSuccess, LoggingEvent::AsyncSuccess] {
            assert_eq!(details.get(event.key()), Some(&Json::Bool(true)));
        }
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
    let state = Arc::into_inner(logging(0.0).state)
        .unwrap()
        .into_inner()
        .unwrap();
    let log = ports.call_log(state, &data);
    assert_eq!(log.logging().call_details(), Some(&data));
    assert_eq!(
        ports.failure_log(&data).logging().call_details(),
        Some(&data)
    );
}
