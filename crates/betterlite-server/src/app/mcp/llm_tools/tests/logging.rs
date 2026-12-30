use super::{JsonValue, json};
use super::{
    McpLlmTools, McpState, Record, RecordingProxyHooks, UserAPIKeyAuth, boot, caller,
    install_hooks_service, post_gateway, proxy_logging, shutdown,
};
use crate::app::inference::success_logging::tests::recording::record_successes;
use async_trait::async_trait;
use betterlite_auth::resolved_key::credential::safe_hash_api_key;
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
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::task::JoinSet;
use uuid::Uuid;

#[derive(Default)]
struct Capture(Mutex<Vec<String>>, Option<Vec<String>>);

#[rstest]
#[case::denied(403, true)]
#[case::backend(503, false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn callback_guardrail_details(#[case] status: u16, #[case] blocked_content: bool) {
    use super::super::hooks::dispatch_error;
    use betterlite_server_mcp::mcp::tool_call::error::{CallError, DispatchError};
    let original = ProxyHookError::GuardrailRaised {
        message: "original guardrail verdict".to_owned(),
        guardrail_name: Some("catalog".to_owned()),
        status,
        blocked_content,
    };
    let received = Box::pin(recorded_failure(|tools| {
        let cause = DispatchError::Call(CallError::Hook(original.clone()));
        dispatch_error(cause, &tools.rejection)
    }))
    .await;
    assert_eq!(received, original);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn callback_sensitive_route() {
    use super::super::hooks::{capture, rejected};
    use betterlite_server_guardrails::guardrails::callback_caps::errors::SensitiveRouteError;
    let original = ProxyHookError::SensitiveDataRoute(Box::new(SensitiveRouteError {
        guardrail_name: Some("redact".to_owned()),
        session_id: "session".to_owned(),
        route_to_model: "private".to_owned(),
        sticky_session_routing: true,
        detection_info: BTreeMap::from([("entity_type".to_owned(), json!("EMAIL"))]),
    }));
    let callback = Box::pin(recorded_failure(|tools| {
        capture(original.clone(), &tools.rejection)
    }))
    .await;
    assert_eq!(callback, original);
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
            assert_eq!(
                spend.get("requested_mcp_servers").cloned(),
                self.1
                    .as_ref()
                    .map(|names| serde_json::to_value(names).unwrap())
            );
            assert_eq!(spend["allowed_server_count"], 1_u64);
            assert_eq!(spend["tool_count_total"], 1_u64);
            assert_eq!(spend["per_server_tool_counts"]["alpha"], 1_u64);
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
        let meta = &details["metadata"];
        assert_eq!(meta["user_api_key_team_alias"], "platform");
        assert_eq!(meta["user_api_key_org_alias"], "engineering");
        assert_eq!(meta["user_api_key_spend"].to_string(), "7.5");
        assert_eq!(meta["user_api_key_alias"], "lab");
        assert_eq!(meta["user_api_key_project_alias"], "research");
        assert_eq!(meta["user_api_key_project_id"], "science");
        assert_eq!(meta["user_api_key_user_id"], "member");
        assert_eq!(meta["user_api_key_team_id"], "ops");
        assert_eq!(meta["user_api_key_end_user_id"], "customer");
        assert_eq!(meta["user_api_key_hash"], safe_hash_api_key("sk-sensitive"));
        assert_eq!(meta["agent_execution_mode"], "delegated");
        assert_eq!(meta["verified_human_user_id"], "human");
        assert_eq!(meta["actor_agent_id"], "assistant");
        assert_eq!(meta["target_agent_id"], "specialist");
        assert_eq!(meta["billing_agent_id"], "assistant");
        assert_eq!(meta["agent_id"], "specialist");
        assert_eq!(meta["user_api_key_budget_reservation"]["id"], "reserved");
        assert_eq!(
            meta["user_api_key_matched_model_access_groups"],
            json!(["research-models"])
        );
        assert!(!meta.to_string().contains("sk-sensitive"));
        self.0.lock().unwrap().push("post".to_owned());
        let mut reply = call.response.clone();
        reply.mcp_tool_call_response =
            serde_json::from_value(json!([{"type":"text","text":"rewritten"}])).unwrap();
        Ok(Some(reply))
    }
}

#[rstest]
#[case::filtered("litellm_proxy/mcp/alpha", Some(vec!["alpha".to_owned()]))]
#[case::unfiltered("litellm_proxy", None)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logged_tools(#[case] url: &str, #[case] requested: Option<Vec<String>>) {
    let record = Arc::new(Record::default());
    let mut tasks = JoinSet::new();
    let (_app, state) = boot(&record, &mut tasks).await;
    let capture = Arc::new(Capture(Mutex::default(), requested));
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
    let mut data = json!({"model":"mcp-model","input":"test","tools":[{"type":"mcp","server_label":"alpha","require_approval":"never"}]});
    data["tools"][0]["server_url"] = JsonValue::from(url);
    attributed_call(&state, &data).await;
    {
        let requests = record.requests.lock().unwrap();
        assert!(requests.last().unwrap().to_string().contains("rewritten"));
    };
    shutdown(&state, &mut tasks).await;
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
#[case::denied(ExecuteError::Http { status: 403 }, 403)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logged_challenge(#[case] source: ExecuteError, #[case] status: u16) {
    let detail = source.to_string();
    let failure = Box::pin(recorded_failure(|_| source)).await;
    assert!(is_client_error(&failure));
    assert_eq!(failure, ProxyHookError::Http { status, detail });
}

async fn start_call(tools: &McpLlmTools) -> (LogRequest, CallContext) {
    let start = tools.now();
    let mut data = json!({
            "model":"MCP: alpha-echo","call_type":"call_mcp_tool",
            "input":[{"role":"tool","content":"go"}]
    });
    data["litellm_call_id"] = JsonValue::from(tools.new_call_id());
    let request = LogRequest {
        start: Some(start),
        route: "/responses/mcp/call_tool",
        data: serde_json::from_value(data).unwrap(),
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

async fn recorded_failure<F>(source: F) -> ProxyHookError
where
    F: FnOnce(&McpLlmTools) -> ExecuteError,
{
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
    let error = source(&tools);
    tools
        .post_call_failure_hook(&request, &context, &error, 0)
        .await
        .unwrap();
    let errors = logged.hooks.handed_failures();
    assert_eq!(errors.len(), 1);
    let details = logged.hooks.failure_logging().first().unwrap().details();
    assert!(details.start_time.is_some());
    assert_eq!(
        details.first_api_call_start_time,
        Some(JsonValue::from(DateTime::UNIX_EPOCH.to_rfc3339()))
    );
    shutdown(&state, &mut tasks).await;
    errors.first().unwrap().error.clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_function_failure() {
    let record = Arc::default();
    let mut tasks = JoinSet::new();
    let (app, state) = boot(&record, &mut tasks).await;
    let logged = proxy_logging().unwrap();
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&logged.hooks),
    );
    let data = json!({"model":"mcp-model","messages":[{"role":"user","content":"go"}],"tools":[
        {"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha","require_approval":"never"},
        {"type":"function","function":{"name":"ordinary","parameters":{"type":"object","properties":{}}}}
    ]});
    let (status, body) = post_gateway(app, "/v1/chat/completions", &data).await;
    assert!(status.is_success(), "{body}");
    let failures = logged.hooks.handed_failures();
    let [failed] = failures.as_slice() else {
        panic!("expected a single lookup failure")
    };
    assert!(matches!(&failed.error, ProxyHookError::Other(_)));
    assert!(!is_client_error(&failed.error));
    assert_eq!(*record.actions.lock().unwrap(), ["list", "model", "model"]);
    assert!(
        record
            .requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .to_string()
            .contains("Error executing tool:")
    );
    shutdown(&state, &mut tasks).await;
}

pub(super) fn chosen_name(body: &JsonValue) -> &'static str {
    if body["tools"].as_array().is_some_and(|tools| {
        tools
            .iter()
            .any(|tool| tool["function"]["name"] == "ordinary")
    }) {
        "ordinary"
    } else {
        "alpha-echo"
    }
}

fn delegated_key() -> UserAPIKeyAuth {
    use betterlite_auth::{
        managed_admission::managed_token,
        request_quota_view::{RequestQuotaViewExt as _, ServerOnlyFields},
    };
    let fields = serde_json::from_str(
        r#"{
        "agent_id":"assistant","matched_model_access_groups":["research-models"],
        "budget_reservation":{"id":"reserved"},
        "user_id":"member","team_id":"ops","end_user_id":"customer",
        "team_alias":"platform","organization_alias":"engineering","spend":7.5,
        "project_id":"science","project_alias":"research","key_alias":"lab","api_key":"sk-sensitive",
        "object_permission":{"object_permission_id":"allowed","mcp_servers":["alpha"]}
    }"#,
    ).unwrap();
    let delegated = serde_json::from_value(json!({
        "agent_id":"assistant","mode":"delegated","user_id":"human"
    }))
    .unwrap();
    let mut key = managed_token(fields, Some(delegated)).unwrap();
    key.attach_server_only_fields(ServerOnlyFields {
        invoked_agent_id: Some("specialist".to_owned()),
        managed_agent_policy: None,
        invoked_agent_policy: None,
        source_team_rpm_limits: None,
    });
    key
}

async fn attributed_call(state: &Arc<super::ServerState>, data: &JsonValue) {
    use crate::{auth_context::key_context, routes::tests::router};
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::Request,
    };
    use betterlite_auth::auth_key_lookup::KeyLookupOutcome;
    use tower::ServiceExt as _;
    let auth = key_context(&KeyLookupOutcome {
        auth: delegated_key(),
        hashed_token: safe_hash_api_key("sk-sensitive"),
    });
    let request = Request::post("/responses")
        .extension(auth)
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap();
    let response = router(Arc::clone(state), Router::new(), Router::new())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(status.is_success(), "{body:?}");
}
