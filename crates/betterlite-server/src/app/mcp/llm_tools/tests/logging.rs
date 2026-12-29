use super::{
    McpLlmTools, McpState, Record, RecordingProxyHooks, UserAPIKeyAuth, boot, caller,
    install_hooks_service, logging_wiring, post_gateway, proxy_logging,
};
use crate::app::inference::success_logging::tests::recording::record_successes;
use async_trait::async_trait;
use betterlite_core::api::{
    request_principal_metadata::PrincipalFacts,
    responses_mcp_execute::{
        McpToolExecution as _,
        error::ExecuteError,
        logging::{ExecutionLog as _, LogRequest},
        records::CallContext,
    },
};
use betterlite_logging::{
    callback_logger::{CallbackLogger, error::LoggerError, event::LoggerEvent},
    mcp_tool_hook::types::{McpPostCallResponse, McpToolHookCall},
    registry::{identity::CallbackIdentity, phases::CallbackList, sink::CallbackSink},
};
use betterlite_server_guardrails::guardrails::callback_caps::errors::{
    ProxyHookError, is_client_error,
};
use chrono::DateTime;
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::task::JoinSet;
use uuid::Uuid;

#[derive(Default)]
struct Capture(Mutex<Vec<String>>);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn callback_guardrail_details() {
    let blocked = ExecuteError::Guardrail {
        guardrail: "catalog".to_owned(),
    };
    assert_eq!(
        recorded_failure(&blocked).await,
        ProxyHookError::GuardrailRaised {
            message: blocked.to_string(),
            guardrail_name: Some("catalog".to_owned()),
            status: 400,
            blocked_content: true,
        }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn callback_sensitive_route() {
    use super::super::hooks::rejected;
    let private = ExecuteError::Pii {
        guardrail: "redact".to_owned(),
        entity: "EMAIL".to_owned(),
    };
    let callback = recorded_failure(&private).await;
    let ProxyHookError::SensitiveDataRoute(route) = &callback else {
        panic!("sensitive data must retain its guardrail category")
    };
    assert_eq!(route.guardrail_name.as_deref(), Some("redact"));
    assert_eq!(route.detection_info["entity_type"], "EMAIL");
    assert!(
        matches!(rejected(callback), ExecuteError::Pii { guardrail, entity }
        if guardrail == "redact" && entity == "EMAIL")
    );
}

#[test]
fn typed_callback_errors() {
    use super::super::hooks::log_error;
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
        if event.payload.call_type == "list_mcp_tools" {
            let metadata = serde_json::to_value(event.litellm_metadata.as_ref()).unwrap();
            let spend = &metadata["spend_logs_metadata"];
            assert_eq!(spend["mcp_operation"], "list_tools");
            assert_eq!(spend["source"], "responses");
            assert_eq!(spend["requested_mcp_servers"], json!(["alpha"]));
            assert_eq!(spend["allowed_server_count"], 1);
            assert_eq!(spend["tool_count_total"], 1);
            assert_eq!(spend["per_server_tool_counts"]["alpha"], 1);
            assert_eq!(spend["per_server_list_outcomes"]["alpha"]["status"], "ok");
        }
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

#[rstest]
#[case::challenge(ExecuteError::Http { status: 401 }, 401)]
#[case::arguments(ExecuteError::ArgumentType, 400)]
#[case::unoffered(ExecuteError::UnofferedTool, 403)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logged_challenge(#[case] source: ExecuteError, #[case] status: u16) {
    let failure = recorded_failure(&source).await;
    assert!(is_client_error(&failure));
    assert_eq!(
        failure,
        ProxyHookError::Http {
            status,
            detail: source.to_string()
        }
    );
}

async fn start_call(tools: &McpLlmTools) -> (LogRequest, CallContext) {
    let start = tools.now();
    let request = LogRequest {
        start: Some(start),
        route: "/responses/mcp/call_tool",
        data: serde_json::from_value(json!({
            "model":"MCP: alpha-echo","call_type":"call_mcp_tool",
            "litellm_call_id":tools.new_call_id(),"input":[{"role":"tool","content":"go"}]
        }))
        .unwrap(),
    };
    let active = tools.initialize(&request).await.unwrap().unwrap();
    active.pre_call(&request).await.unwrap();
    let fields = serde_json::to_value(active.model_call_details()).unwrap();
    assert_eq!(fields["litellm_call_id"], Uuid::nil().to_string());
    assert_eq!(fields["api_call_start_time"], start.to_rfc3339());
    drop(active);
    let context = CallContext {
        auth: tools.key.as_deref().cloned(),
        principal: PrincipalFacts::default(),
        call_id: None,
        trace_id: None,
        tags: Vec::new(),
        guardrail_context: BTreeMap::new(),
        proxy_logging: true,
        key_header_name: None,
        upstream_header_names: Vec::new(),
    };
    (request, context)
}

async fn recorded_failure(source: &ExecuteError) -> ProxyHookError {
    let record = Arc::default();
    let mut tasks = JoinSet::new();
    let (_app, state) = boot(&record, &mut tasks).await;
    let logged = proxy_logging().unwrap();
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&logged.hooks),
    );
    let mut tools = McpLlmTools::<UserAPIKeyAuth>::from_state(&state);
    tools.snapshot(&McpState::shared(&state)).await;
    tools.key = Some(Arc::new(caller(r#"{"user_id":"member"}"#)));
    tools.now = || DateTime::UNIX_EPOCH;
    tools.id = Uuid::nil;
    let (request, context) = start_call(&tools).await;
    tools
        .post_call_failure_hook(&request, &context, source, 0)
        .await
        .unwrap();
    let errors = logged.hooks.handed_failures();
    assert_eq!(errors.len(), 1);
    let details = logged.hooks.failure_logging().first().unwrap().details();
    assert!(details.start_time.is_some());
    assert_eq!(
        details.first_api_call_start_time,
        Some(json!(DateTime::UNIX_EPOCH.to_rfc3339()))
    );
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
    tasks.shutdown().await;
    errors.first().unwrap().error.clone()
}
