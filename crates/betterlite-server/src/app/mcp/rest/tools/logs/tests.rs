#![cfg(test)]

use std::sync::{Arc, Mutex};

use betterlite_logging::logging_state::{LoggingState, events::LoggingEvent};
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::ops_execution::{
    logging::CallRecord,
    types::{CallFailure, RequestData},
};
use chrono::Utc;
use tokio::sync::OnceCell;

use super::{CallLog as _, Log, ToolCallLog as _, ToolCallLogs as _, ToolCallMetadata};
use crate::app::{inference::attempt_metadata::tests::logging, mcp::rest::tools::tests::ports};

fn log_state() -> LoggingState {
    let handle = logging(0.0);
    Arc::into_inner(handle.state).unwrap().into_inner().unwrap()
}

#[tokio::test]
async fn metadata_and_error_result() {
    let ports = ports();
    let state = log_state();
    let original_model = state.model.clone();
    let log = Log {
        server: Arc::clone(&ports.state),
        pending: Arc::new(Mutex::new(Some(state))),
        data: RequestData::new(),
        failed: OnceCell::new(),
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
    check_logged_details(&log, &original_model);
    let failure = CallFailure::new("MCPToolResultError", "failure", "");
    log.record(CallRecord::Failure(&failure), at, at)
        .await
        .unwrap();
    assert!(log.failed.get().is_some());
}

fn check_logged_details(log: &Log, original_model: &str) {
    let pending = log.pending.lock().unwrap();
    let state = pending.as_ref().unwrap();
    assert_eq!(state.model, original_model);
    let details = &state.model_call_details;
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

use crate::{
    management_effects::wrapper::default_management_auth,
    proxy_logging::{state::callbacks::install_hooks_service, testing::RecordingProxyHooks},
};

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

use rstest::rstest;

#[rstest]
#[case::direct(false)]
#[case::virtual_call(true)]
#[tokio::test]
async fn callback_state_keeps_tool_and_block(#[case] nested: bool) {
    use super::super::tests::{
        ManagedProbe, authorized_user, filtered_ports, install_managed, tool_server,
    };
    let services = filtered_ports("pre_mcp_call", false).await;
    let mut server = tool_server();
    server.fields.mcp_info = Some(
        serde_json::from_str(
            r#"{"server_name":"toolsrv","mcp_server_cost_info":{"input_cost_per_token":0.5}}"#,
        )
        .unwrap(),
    );
    install_managed(&services, &server).await;
    let log = Log {
        server: Arc::clone(&services.state),
        pending: Arc::new(Mutex::new(Some(log_state()))),
        data: RequestData::new(),
        failed: OnceCell::new(),
    };
    let probe = ManagedProbe {
        ports: &services,
        server: &server,
        caller: &authorized_user(),
        root: None,
        arguments: &RequestData::from([("query".to_owned(), Json::Text("forbidden".to_owned()))]),
    };
    let rejection = probe.reject(nested, &log).await;
    let response = rejection.reply(None);
    assert_eq!(response.status, 400);
    assert!(response.body.contains("forbidden"));
    let failure = rejection.call_failure();
    let now = Utc::now().fixed_offset();
    log.record(CallRecord::Failure(&failure), now, now)
        .await
        .unwrap();
    check_callback_state(&log);
}

fn check_callback_state(log: &Log) {
    let state = log.failed.get().unwrap().lock().unwrap();
    let details = serde_json::to_value(&state.model_call_details).unwrap();
    assert_eq!(state.model, "MCP: toolsrv-serialize");
    assert_eq!(details["model"], state.model);
    let tool = &details["mcp_tool_call_metadata"];
    assert_eq!(tool["mcp_session_id"], "session");
    assert_eq!(tool["namespaced_tool_name"], "toolsrv/serialize");
    assert_eq!(
        tool["mcp_server_cost_info"]["input_cost_per_token"],
        0.5_f64
    );
    let records = &details["litellm_params"]["metadata"]["standard_logging_guardrail_information"];
    assert_eq!(records.as_array().unwrap().len(), 1);
    assert_eq!(records[0]["guardrail_status"], "guardrail_intervened");
    assert_eq!(records[0]["guardrail_name"], "filter");
    let params = serde_json::to_value(&state.litellm_params).unwrap();
    assert_eq!(
        &params["metadata"]["standard_logging_guardrail_information"],
        records
    );
}

use async_trait::async_trait;
use betterlite_logging::{
    callback_logger::{CallbackLogger, error::LoggerError, event::LoggerEvent},
    registry::{
        Registration, identity::CallbackIdentity, phases::CallbackList, sink::CallbackSink,
    },
};
use indexmap::IndexMap;

#[derive(Default)]
struct BlockEvents(Mutex<Vec<Arc<LoggerEvent>>>);

#[async_trait]
impl CallbackLogger for BlockEvents {
    fn callback_name(&self) -> &'static str {
        "mcp_blocks"
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}

use super::Ports;
use crate::api::mcp_rest_tool_execution::{
    ToolCallState,
    flow::{CallToolRequest, call_tool_rest_api},
};

fn blocked_state(services: &Arc<Ports>) -> ToolCallState<Ports, Ports> {
    use super::super::pre_call::RestPreCall;
    use crate::app::inference::pre_call::pre_call_step;
    ToolCallState {
        ports: Arc::clone(services),
        logs: Arc::clone(services),
        pre_call: Arc::new(RestPreCall {
            ports: Arc::clone(services),
            step: pre_call_step(&services.state),
        }),
        registry: Arc::clone(&services.mcp.core.registry.servers),
        network: services.state.trusted_network.settings.as_ref().clone(),
    }
}

fn register_failure(services: &Ports) -> Arc<BlockEvents> {
    let events = Arc::new(BlockEvents::default());
    let shared = &services.state.shared;
    let registered = shared.callbacks.write().unwrap().register(
        CallbackIdentity {
            class_name: "BlockEvents".to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::<BlockEvents>::clone(&events)),
        CallbackList::Failure,
    );
    assert_eq!(registered, Registration::Registered);
    events
}

fn failure_event(events: &BlockEvents) -> Arc<LoggerEvent> {
    let failures = events.0.lock().unwrap();
    let [event] = failures.as_slice() else {
        panic!("expected one MCP failure event")
    };
    Arc::clone(event)
}

fn assert_failure(event: &LoggerEvent, name: &str) {
    assert_eq!(
        event.payload.litellm_call_id.as_deref(),
        Some("blocked-mcp")
    );
    let Some([decision]) = event.payload.guardrail_information.as_deref() else {
        panic!("expected one guardrail decision")
    };
    assert_eq!(decision.guardrail_name, Some(Some(name.to_owned())));
    assert_eq!(
        decision.guardrail_status,
        Some(Some("guardrail_intervened".to_owned()))
    );
}

#[rstest]
#[case::direct((false, false))]
#[case::raw_direct((false, true))]
#[case::virtual_call((true, false))]
#[case::raw_virtual((true, true))]
#[tokio::test]
async fn rest_block_logs_once(#[case] mode: (bool, bool)) {
    use super::super::tests::{filtered_ports, install_managed, tool_server};
    let (nested, raw) = mode;
    let services = Arc::new(filtered_ports("pre_mcp_call", raw).await);
    // A virtual call must block on the outer request, before any server can be resolved.
    let body: &[u8] = if nested {
        br#"{"name":"mcp_tool_call","arguments":{"tool_name":"toolsrv-serialize","arguments":{"query":"forbidden"}}}"#
    } else {
        install_managed(&services, &tool_server()).await;
        br#"{"server_id":"toolsrv","name":"toolsrv-serialize","arguments":{"query":"forbidden"}}"#
    };
    let event = rest_failure(&blocked_state(&services), body, 400, "forbidden").await;
    assert_failure(&event, "filter");
}

#[rstest]
#[case::ordinary(false)]
#[case::raw(true)]
#[tokio::test]
async fn signer_rejection_keeps_the_decision(#[case] raw: bool) {
    use super::super::tests::guardrail_ports;
    let services = Arc::new(
        guardrail_ports(&format!(
            "guardrails:
  - guardrail_name: signer
    litellm_params:
      guardrail: mcp_jwt_signer
      mode: pre_mcp_call
      default_on: true
      scan_raw_request: {raw}
      required_claims: [email]"
        ))
        .await,
    );
    let event = rest_failure(
        &blocked_state(&services),
        VIRTUAL_CALL,
        403,
        "required claims",
    )
    .await;
    assert_failure(&event, "signer");
}

const VIRTUAL_CALL: &[u8] =
    br#"{"name":"mcp_tool_call","arguments":{"tool_name":"toolsrv-serialize","arguments":{}}}"#;

async fn rest_failure(
    state: &ToolCallState<Ports, Ports>,
    body: &[u8],
    status: u16,
    message: &str,
) -> Arc<LoggerEvent> {
    use super::super::tests::authorized_user;
    use http::Request;
    let events = register_failure(&state.ports);
    let path = "/mcp-rest/tools/call";
    let parts = Request::post(path)
        .header("x-litellm-call-id", "blocked-mcp")
        .body(())
        .unwrap()
        .into_parts()
        .0;
    let request = CallToolRequest {
        body,
        header_pairs: &[],
        parts: &parts,
        peer: None,
        base_url: None,
        request_path: path,
        original_path: None,
    };
    let reply = Box::pin(call_tool_rest_api(state, &authorized_user(), request)).await;
    assert_eq!(reply.status, status, "{}", reply.body);
    assert!(reply.body.contains(message), "{}", reply.body);
    failure_event(&events)
}

use crate::pre_call::{
    failure::{PreCallError, PreCallFailure},
    key::PreCallKey,
    ports::{PreCallHooks, TagBudgets},
    rewrites::RequestModel,
    route_type::RouteType,
    step_port::{PreCall, PreCallInput, PreCallOutput},
};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};

struct Exhausted;

impl PreCallKey for Exhausted {
    fn team_id(&self) -> Option<&str> {
        None
    }
    fn key_aliases(&self) -> Option<&JsonMap> {
        None
    }
    fn key_router_settings(&self) -> Option<&JsonValue> {
        None
    }
}

#[async_trait]
impl PreCallHooks<Self> for Exhausted {
    async fn pre_call_hook(
        &self,
        _key: &Self,
        mut data: JsonMap,
        _route_type: RouteType,
        _skip_guardrails: bool,
    ) -> Result<JsonMap, PreCallFailure> {
        let mut metadata = JsonMap::new();
        metadata.insert(
            "tags".to_owned(),
            JsonValue::Array(vec![JsonValue::String("spent".to_owned())]),
        );
        data.insert("metadata".to_owned(), JsonValue::Object(metadata));
        Ok(data)
    }
}

#[async_trait]
impl TagBudgets<Self> for Exhausted {
    async fn skips_budget(&self, _route: &str, _model: &RequestModel) -> bool {
        false
    }
    async fn check_tags(&self, tags: &[String], _key: &Self) -> Result<(), PreCallFailure> {
        assert_eq!(tags, ["spent"]);
        Err(PreCallFailure::Http {
            status: 429,
            detail: JsonValue::String("tag budget".to_owned()),
        })
    }
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Exhausted {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        let redactor = Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap());
        let mut step = PreCallStep::standalone(PreCallSettings::default(), redactor);
        step.ports.hooks = Arc::new(Self);
        step.ports.tag_budgets = Arc::new(Self);
        let request = PreCallInput {
            key: self,
            data: input.data,
            request: input.request,
            route_type: input.route_type,
            version: input.version,
            model: input.model,
            skip_guardrails: input.skip_guardrails,
        };
        Box::pin(step.run(request.data.clone(), &request, None)).await
    }
}

#[tokio::test]
async fn hook_added_tag_keeps_failure_logging() {
    let mut state = blocked_state(&Arc::new(ports()));
    state.pre_call = Arc::new(Exhausted);
    let event = rest_failure(&state, VIRTUAL_CALL, 429, "tag budget").await;
    assert_eq!(
        event.payload.litellm_call_id.as_deref(),
        Some("blocked-mcp")
    );
}
