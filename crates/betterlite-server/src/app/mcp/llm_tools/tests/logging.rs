use super::{Record, boot, logging_wiring, post_gateway};
use crate::app::inference::success_logging::tests::recording::record_successes;
use async_trait::async_trait;
use betterlite_logging::{
    callback_logger::{CallbackLogger, error::LoggerError, event::LoggerEvent},
    mcp_tool_hook::types::{McpPostCallResponse, McpToolHookCall},
    registry::{identity::CallbackIdentity, phases::CallbackList, sink::CallbackSink},
};
use indexmap::IndexMap;
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::task::JoinSet;

#[derive(Default)]
struct Capture(Mutex<Vec<String>>);

#[test]
fn typed_callback_errors() {
    use super::super::hooks::log_error;
    use betterlite_core::api::responses_mcp_execute::error::ExecuteError;
    use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
    use betterlite_server_mcp::mcp::ops_execution::logging::LogError;

    let blocked = ProxyHookError::GuardrailRaised {
        message: "tool blocked".to_owned(),
        guardrail_name: Some("review".to_owned()),
        status: 403,
        blocked_content: true,
    };
    assert!(matches!(
        log_error(LogError::Guardrail(blocked)),
        ExecuteError::Guardrail {guardrail} if guardrail == "review"
    ));
    assert!(matches!(
        log_error(LogError::Cancelled),
        ExecuteError::Logging
    ));
    assert!(matches!(
        log_error(LogError::Failed("unavailable".to_owned())),
        ExecuteError::Logging
    ));
}

#[async_trait]
impl CallbackLogger for Capture {
    fn callback_name(&self) -> &'static str {
        "mcp_recording"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.0.lock().unwrap().push(event.payload.call_type.clone());
        Ok(())
    }

    async fn async_post_mcp_tool_call_hook(
        &self,
        call: McpToolHookCall<'_>,
    ) -> Result<Option<McpPostCallResponse>, LoggerError> {
        let details = serde_json::to_value(call.kwargs).unwrap();
        assert_eq!(details["mcp_tool_call_metadata"]["name"], "echo");
        assert!(details["api_call_start_time"].is_string());
        self.0.lock().unwrap().push("post".to_owned());
        let mut reply = call.response.clone();
        reply.mcp_tool_call_response =
            serde_json::from_value(json!([{"type":"text","text":"rewritten"}])).unwrap();
        Ok(Some(reply))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logged_tools() {
    let record = Arc::new(Record::default());
    let mut tasks = JoinSet::new();
    let (app, state) = boot(&record, &mut tasks).await;
    let capture = Arc::new(Capture::default());
    record_successes(&state, &capture);
    let identity = CallbackIdentity {
        class_name: capture.callback_name().to_owned(),
        attributes: IndexMap::new(),
    };
    let _registration = state.shared.callbacks.write().unwrap().register(
        identity,
        CallbackSink::Logger(Arc::<Capture>::clone(&capture)),
        CallbackList::Callbacks,
    );
    let data = json!({"model":"mcp-model","input":"test","tools":[{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha","require_approval":"never"}]});
    let (status, body) = post_gateway(app, "/responses", &data).await;
    assert!(status.is_success(), "{body}");
    assert!(
        record
            .requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .to_string()
            .contains("rewritten")
    );
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
    tasks.shutdown().await;
    let events = capture.0.lock().unwrap();
    let count = |label: &str| {
        events
            .iter()
            .filter(|entry| entry.as_str() == label)
            .count()
    };
    assert_eq!(count("post"), 1, "{events:?}");
    assert_eq!(count("call_mcp_tool"), 1, "{events:?}");
    assert!(count("list_mcp_tools") > 0, "{events:?}");
}
