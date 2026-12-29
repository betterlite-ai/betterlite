use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_logging::callback_logger::{CallbackLogger, error::LoggerError, event::LoggerEvent};
use betterlite_logging::mcp_tool_hook::types::{McpPostCallResponse, McpToolHookCall};
use betterlite_logging::registry::{
    Registration, identity::CallbackIdentity, phases::CallbackList, sink::CallbackSink,
};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use uuid::Uuid;

use super::{READER_CALL, master_key_config, mount_reader, send, state_for, text};
use crate::app::mcp::{rest::tools::Ports, state::McpState};
use crate::proxy_logging::{state::callbacks::install_hooks_service, testing::RecordingProxyHooks};
use crate::state::ServerState;

#[derive(Default)]
struct BlockingCallback {
    inspections: Mutex<Vec<String>>,
    failures: Mutex<Vec<Arc<LoggerEvent>>>,
    successes: Mutex<Vec<Arc<LoggerEvent>>>,
}

#[async_trait]
impl CallbackLogger for BlockingCallback {
    fn callback_name(&self) -> &'static str {
        "blocking_mcp_callback"
    }

    async fn async_post_mcp_tool_call_hook(
        &self,
        call: McpToolHookCall<'_>,
    ) -> Result<Option<McpPostCallResponse>, LoggerError> {
        assert!(call.kwargs.contains_key("mcp_tool_call_metadata"));
        assert_eq!(
            call.kwargs.get("litellm_call_id"),
            Some(&Json::Text(Uuid::nil().to_string()))
        );
        let [Json::Object(content)] = call.original.content.as_slice() else {
            panic!("expected one upstream content block");
        };
        let Some(Json::Text(text)) = content.get("text") else {
            panic!("expected upstream text");
        };
        self.inspections.lock().unwrap().push(text.clone());
        call.original.is_error = true;
        call.response.mcp_tool_call_response =
            serde_json::from_str(r#"[{"type":"text","text":"MCP inspection blocked the result"}]"#)
                .unwrap();
        Ok(None)
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.failures.lock().unwrap().push(event);
        Ok(())
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.successes.lock().unwrap().push(event);
        Ok(())
    }
}

fn install_loggers(state: &ServerState) -> (Arc<RecordingProxyHooks>, Arc<BlockingCallback>) {
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let callback = Arc::new(BlockingCallback::default());
    let registered = state.shared.callbacks.write().unwrap().register(
        CallbackIdentity {
            class_name: "BlockingMcpCallback".to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::<BlockingCallback>::clone(&callback)),
        CallbackList::Callbacks,
    );
    assert_eq!(registered, Registration::Registered);
    (hooks, callback)
}

#[tokio::test]
async fn logs_blocked_tool_once() {
    let state = state_for(&master_key_config());
    let (hooks, callback) = install_loggers(&state);
    let mcp = McpState::shared(&state);
    let _backend = Ports::with_call_id(
        Arc::clone(&mcp),
        Arc::clone(&state),
        Arc::clone(mcp.upstream.as_ref().unwrap()),
        Uuid::nil,
    )
    .unwrap()
    .share();
    let (app, mut tasks) = mount_reader(&state).await;
    let response = send(&app, "/mcp/", READER_CALL).await;
    assert_eq!(response.status(), StatusCode::OK);
    let payload = text(response).await;
    assert!(
        payload.contains("MCP inspection blocked the result"),
        "{payload}"
    );
    assert!(payload.contains(r#""isError":true"#), "{payload}");
    assert!(!payload.contains("done reading"), "{payload}");
    assert_eq!(
        callback.inspections.lock().unwrap().as_slice(),
        ["done reading"]
    );
    {
        let failed = callback.failures.lock().unwrap();
        let [event] = failed.as_slice() else {
            panic!("expected one failure record");
        };
        assert_eq!(event.payload.litellm_call_id, Some(Uuid::nil().to_string()));
    }
    assert!(callback.successes.lock().unwrap().is_empty());
    assert_eq!(hooks.calls().failures, 1);
    tasks.shutdown().await;
}
