#![allow(
    clippy::too_many_lines,
    reason = "each routing scenario drives several requests through one shared server state and asserts the recorded deployment calls in order"
)]

use std::collections::BTreeMap;
use std::mem::take;
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_advisor::sub_call::{AdvisorSubCall, AdvisorSubCalls as _};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::skills::wiring::messages::MessagesDispatchService as _;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::cooldown_decisions::failure::FailureClass;
use indexmap::IndexMap;

use super::super::advisor::{AdvisorPorts, AdvisorTransport};
use super::super::messages::MessagesDispatchAdapter;
use super::super::routing::SkillsRouting;
use super::super::routing::attempt::{class_for_status, named_class};
use super::support::{dispatch_input, load, load_with_environment, object};
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::routes::tests::state_for;
use crate::state::ServerState;

struct BodyDispatch {
    body: JsonMap,
}

#[async_trait]
impl MessagesDispatch for BodyDispatch {
    async fn dispatch(&self, _data: JsonMap) -> Result<MessagesOutcome, MessagesCallError> {
        Ok(MessagesOutcome::Message {
            body: self.body.clone(),
            hidden: JsonMap::new(),
        })
    }
}

struct FailingDispatch;

#[async_trait]
impl MessagesDispatch for FailingDispatch {
    async fn dispatch(&self, _data: JsonMap) -> Result<MessagesOutcome, MessagesCallError> {
        Err(MessagesCallError::Call(Box::new(CallFailure {
            status: Some(429_u16),
            message: String::from("slow down"),
            error_type: None,
            param: Some(String::from("messages")),
            headers: BTreeMap::new(),
            timeout: None,
            cooldown: None,
        })))
    }
}

struct RecordingDispatch {
    body: JsonMap,
    calls: Mutex<Vec<JsonMap>>,
}

impl RecordingDispatch {
    fn new(body: &str) -> Self {
        Self {
            body: object(body),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn take(&self) -> Vec<JsonMap> {
        let mut calls = self.calls.lock().unwrap();
        take(&mut calls)
    }
}

#[async_trait]
impl MessagesDispatch for RecordingDispatch {
    async fn dispatch(&self, data: JsonMap) -> Result<MessagesOutcome, MessagesCallError> {
        self.calls.lock().unwrap().push(data);
        Ok(MessagesOutcome::Message {
            body: self.body.clone(),
            hidden: JsonMap::new(),
        })
    }
}

struct EndpointDispatch {
    calls: Mutex<Vec<JsonMap>>,
    failing_keys: Vec<String>,
    status: u16,
    error_type: Option<&'static str>,
    body: JsonMap,
    max_failures: Option<usize>,
    later_failure: Option<(u16, Option<&'static str>)>,
}

impl EndpointDispatch {
    fn new(
        failing_keys: &[&str],
        status: u16,
        error_type: Option<&'static str>,
        body: &str,
        max_failures: Option<usize>,
    ) -> Self {
        let keys = failing_keys.iter().copied().map(str::to_owned).collect();
        Self {
            calls: Mutex::new(Vec::new()),
            failing_keys: keys,
            status,
            error_type,
            body: object(body),
            max_failures,
            later_failure: None,
        }
    }

    fn with_later_failure(mut self, status: u16, error_type: Option<&'static str>) -> Self {
        self.later_failure = Some((status, error_type));
        self
    }

    fn take(&self) -> Vec<JsonMap> {
        let mut calls = self.calls.lock().unwrap();
        take(&mut calls)
    }
}

#[async_trait]
impl MessagesDispatch for EndpointDispatch {
    async fn dispatch(&self, data: JsonMap) -> Result<MessagesOutcome, MessagesCallError> {
        let key = data
            .get("api_key")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        let attempt = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(data);
            calls.len()
        };
        let may_fail = self.max_failures.is_none_or(|limit| attempt <= limit);
        let (status, error_type) = self
            .later_failure
            .filter(|_| attempt > 1_usize)
            .unwrap_or((self.status, self.error_type));
        if may_fail && self.failing_keys.contains(&key) {
            let failure = CallFailure {
                status: Some(status),
                message: format!("endpoint {key} failed"),
                error_type: error_type.map(str::to_owned),
                param: None,
                headers: BTreeMap::new(),
                timeout: None,
                cooldown: None,
            };
            return Err(MessagesCallError::Call(Box::new(failure)));
        }
        Ok(MessagesOutcome::Message {
            body: self.body.clone(),
            hidden: JsonMap::new(),
        })
    }
}

fn sample_call(kwargs: &IndexMap<String, Json>) -> AdvisorSubCall<'_> {
    AdvisorSubCall {
        model: "advisor-test",
        messages: &[],
        tools: None,
        stream: false,
        max_tokens: 16_i64,
        custom_llm_provider: None,
        api_key: None,
        api_base: None,
        metadata: Json::Object(IndexMap::new()),
        stop_sequences: None,
        system: None,
        temperature: None,
        thinking: None,
        tool_choice: None,
        top_k: None,
        top_p: None,
        kwargs,
    }
}

fn ports_for<D: MessagesDispatch + 'static>(
    state: &Arc<ServerState>,
    concrete: Arc<D>,
) -> Arc<AdvisorPorts> {
    let dispatch: Arc<dyn MessagesDispatch> = concrete;
    let routing = SkillsRouting::new(state, Arc::clone(&dispatch));
    Arc::new(AdvisorPorts {
        dispatch,
        routing: Some(routing),
    })
}

fn call_value(call: &JsonMap) -> JsonValue {
    JsonValue::Object(call.clone())
}

fn pointer_str<'value>(value: &'value JsonValue, pointer: &str) -> Option<&'value str> {
    value.pointer(pointer).and_then(JsonValue::as_str)
}

fn assert_deployment_call(
    call: &JsonMap,
    model: &str,
    api_base: &str,
    api_key: &str,
    model_id: &str,
) {
    let value = call_value(call);
    assert_eq!(pointer_str(&value, "/model"), Some(model));
    assert_eq!(pointer_str(&value, "/api_base"), Some(api_base));
    assert_eq!(pointer_str(&value, "/api_key"), Some(api_key));
    assert_eq!(
        pointer_str(&value, "/litellm_metadata/model_info/id"),
        Some(model_id)
    );
}

fn assert_request_only(call: &JsonMap, model: &str) {
    let value = call_value(call);
    assert_eq!(pointer_str(&value, "/model"), Some(model));
    assert!(value.pointer("/api_base").is_none());
    assert!(value.pointer("/api_key").is_none());
    assert!(value.pointer("/litellm_metadata").is_none());
}

fn assert_custom_provider(call: &JsonMap, provider: &str) {
    let value = call_value(call);
    assert_eq!(pointer_str(&value, "/custom_llm_provider"), Some(provider));
}

async fn route_for_team(
    routing: &SkillsRouting,
    model: &str,
    team: Option<&str>,
) -> Result<MessagesOutcome, MessagesCallError> {
    let mut data = JsonMap::new();
    data.insert(String::from("model"), JsonValue::String(model.to_owned()));
    data.insert(String::from("messages"), JsonValue::Array(Vec::new()));
    data.insert(String::from("stream"), JsonValue::Bool(false));
    data.insert(String::from("max_tokens"), JsonValue::from(16_i64));
    if let Some(team) = team {
        let mut metadata = JsonMap::new();
        metadata.insert(
            String::from("user_api_key_team_id"),
            JsonValue::String(team.to_owned()),
        );
        data.insert(String::from("metadata"), JsonValue::Object(metadata));
    }
    routing.anthropic_messages(data).await
}

async fn route_model(
    routing: &SkillsRouting,
    model: &str,
) -> Result<MessagesOutcome, MessagesCallError> {
    route_for_team(routing, model, None).await
}

async fn send_dispatch(adapter: &MessagesDispatchAdapter, model: &str) {
    let mut input = dispatch_input("http://127.0.0.1:1", false);
    let request = input.request.as_mut().unwrap();
    request.model = model.to_owned();
    request.api_base = None;
    request.api_key = None;
    adapter.dispatch(input).await.unwrap();
}

fn error_fields(error: &MessagesCallError) -> (Option<u16>, &str, Option<&str>) {
    match error {
        MessagesCallError::Call(failure) => (
            failure.status,
            failure.message.as_str(),
            failure.error_type.as_deref(),
        ),
        other => panic!("the router did not answer a call failure: {other}"),
    }
}

async fn reservation_error(routing: &SkillsRouting, model: &str, team: &str) -> MessagesCallError {
    let Err(error) = route_for_team(routing, model, Some(team)).await else {
        panic!("the reserved deployment answered the {model} request");
    };
    error
}

fn assert_reserved(error: &MessagesCallError, model: &str) {
    let (status, message, error_type) = error_fields(error);
    assert_eq!(status, Some(400_u16));
    assert_eq!(error_type, Some("BadRequestError"));
    assert!(message.contains("reserved for another team"), "{message}");
    assert!(message.contains(model), "{message}");
}

#[test]
fn skills_routing_maps_provider_error_types_to_failure_classes() {
    let named_cases = [
        (
            "ContextWindowExceededError",
            FailureClass::ContextWindowExceeded,
        ),
        (
            "ContentPolicyViolationError",
            FailureClass::ContentPolicyViolation,
        ),
        ("Timeout", FailureClass::Timeout),
        ("TimeoutError", FailureClass::Timeout),
        ("RateLimitError", FailureClass::RateLimit),
        ("rate_limit_error", FailureClass::RateLimit),
        ("AuthenticationError", FailureClass::Authentication),
        ("authentication_error", FailureClass::Authentication),
        ("BadRequestError", FailureClass::BadRequest),
        ("invalid_request_error", FailureClass::BadRequest),
        ("NotFoundError", FailureClass::NotFound),
        ("PermissionDeniedError", FailureClass::PermissionDenied),
        ("permission_error", FailureClass::PermissionDenied),
        ("ServiceUnavailableError", FailureClass::ServiceUnavailable),
        ("InternalServerError", FailureClass::InternalServer),
        ("internal_server_error", FailureClass::InternalServer),
        ("UnsupportedParamsError", FailureClass::UnsupportedParams),
        ("MidStreamFallbackError", FailureClass::MidStreamFallback),
    ];
    for (name, expected) in named_cases {
        assert_eq!(named_class(name), Some(expected), "{name}");
    }
    assert_eq!(named_class("UnrecognizedError"), None);
    let status_cases = [
        (None, FailureClass::Unclassified),
        (Some(500_u16), FailureClass::InternalServer),
        (Some(408_u16), FailureClass::Timeout),
        (Some(504_u16), FailureClass::Timeout),
        (Some(401_u16), FailureClass::Authentication),
        (Some(403_u16), FailureClass::PermissionDenied),
        (Some(404_u16), FailureClass::NotFound),
        (Some(422_u16), FailureClass::UnprocessableEntity),
        (Some(429_u16), FailureClass::RateLimit),
        (Some(502_u16), FailureClass::BadGateway),
        (Some(503_u16), FailureClass::ServiceUnavailable),
        (Some(400_u16), FailureClass::BadRequest),
    ];
    for (status, expected) in status_cases {
        assert_eq!(class_for_status(status), expected, "{status:?}");
    }
}

#[tokio::test]
async fn skills_advisor_transport_direct_returns_the_reply_body() {
    let body: JsonMap = serde_json::from_str(r#"{"id":"msg_direct"}"#).unwrap();
    let expected = serde_json::from_value::<Json>(JsonValue::Object(body.clone())).unwrap();
    let ports = Arc::new(AdvisorPorts {
        dispatch: Arc::new(BodyDispatch { body }),
        routing: None,
    });
    let transport = AdvisorTransport {
        ports: Arc::downgrade(&ports),
    };
    let kwargs: IndexMap<String, Json> = IndexMap::new();
    let answer = transport.direct(sample_call(&kwargs)).await.unwrap();
    assert_eq!(answer, expected);
}

#[tokio::test]
async fn skills_advisor_transport_translates_gateway_failure() {
    let ports = Arc::new(AdvisorPorts {
        dispatch: Arc::new(FailingDispatch),
        routing: None,
    });
    let transport = AdvisorTransport {
        ports: Arc::downgrade(&ports),
    };
    let kwargs: IndexMap<String, Json> = IndexMap::new();
    let error = transport.executor(sample_call(&kwargs)).await.unwrap_err();
    let MessagesExecuteError::Raised(raised) = error else {
        panic!("the advisor transport did not raise an advisor error");
    };
    assert_eq!(raised.class, "rate_limit_error");
    assert_eq!(raised.message, "slow down");
    assert_eq!(raised.status, Some(429_u16));
    assert_eq!(raised.param.as_deref(), Some("messages"));
    assert!(raised.kind.is_none());
    assert!(raised.code.is_none());
}

#[tokio::test]
async fn skills_advisor_transport_reports_a_detached_transport() {
    let transport = AdvisorTransport { ports: Weak::new() };
    let kwargs: IndexMap<String, Json> = IndexMap::new();
    let error = transport.direct(sample_call(&kwargs)).await.unwrap_err();
    let MessagesExecuteError::Raised(raised) = error else {
        panic!("the detached transport did not raise an advisor error");
    };
    assert_eq!(raised.class, "InternalServerError");
    assert_eq!(raised.status, Some(500_u16));
    assert_eq!(raised.message, "the advisor transport is detached");
}

const UNQUALIFIED_CONFIG: &str = "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: gpt-4o-mini\n      api_base: http://127.0.0.1:1\n      api_key: sk-upstream\n    model_info:\n      id: executor-deployment\n";

const DOUBLE_WILDCARD_CONFIG: &str = "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: gpt-4o-mini\n      api_base: http://127.0.0.1:1\n      api_key: sk-upstream\n    model_info:\n      id: executor-deployment\n  - model_name: advisor-*\n    litellm_params:\n      model: minimax/MiniMax-M2-*\n      api_base: http://127.0.0.1:2\n      api_key: sk-first\n      weight: 1\n    model_info:\n      id: first-wildcard\n  - model_name: advisor-*\n    litellm_params:\n      model: minimax/MiniMax-M2-*\n      api_base: http://127.0.0.1:3\n      api_key: sk-second\n    model_info:\n      id: second-wildcard\n";

const ROUTED_CONFIG: &str = "model_list:\n  - model_name: advisor-test\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: http://127.0.0.1:2\n      api_key: sk-advisor\n    model_info:\n      id: advisor-deployment\n";

#[tokio::test]
async fn skills_advisor_transport_keeps_executor_direct_and_routes_advisor() {
    let state = state_for(&load(ROUTED_CONFIG));
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_recorded"}"#));
    let ports = ports_for(&state, Arc::clone(&recording));
    let transport = AdvisorTransport {
        ports: Arc::downgrade(&ports),
    };
    let kwargs: IndexMap<String, Json> = IndexMap::new();
    let routed = transport.routed(sample_call(&kwargs)).await.unwrap();
    let expected = serde_json::from_str::<Json>(r#"{"id":"msg_recorded"}"#).unwrap();
    assert_eq!(routed, expected);
    let routed_calls = recording.take();
    assert_eq!(routed_calls.len(), 1_usize);
    assert_deployment_call(
        &routed_calls[0],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:2",
        "sk-advisor",
        "advisor-deployment",
    );
    assert_custom_provider(&routed_calls[0], "minimax");
    let value = call_value(&routed_calls[0]);
    assert_eq!(
        value.pointer("/max_tokens").and_then(JsonValue::as_i64),
        Some(16_i64)
    );
    let direct = transport.executor(sample_call(&kwargs)).await.unwrap();
    assert_eq!(direct, expected);
    let direct_calls = recording.take();
    assert_eq!(direct_calls.len(), 1_usize);
    assert_request_only(&direct_calls[0], "advisor-test");
}

#[tokio::test]
async fn skills_dispatch_sends_request_model_without_router_selection() {
    let state = state_for(&load(UNQUALIFIED_CONFIG));
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_recorded"}"#));
    let ports = ports_for(&state, Arc::clone(&recording));
    let adapter = MessagesDispatchAdapter {
        ports: Arc::clone(&ports),
    };
    send_dispatch(&adapter, "messages-test").await;
    send_dispatch(&adapter, "unlisted-model").await;
    let calls = recording.take();
    assert_eq!(calls.len(), 2_usize);
    assert_request_only(&calls[0], "messages-test");
    assert_request_only(&calls[1], "unlisted-model");
}

fn assert_wildcard_call(call: &JsonMap, model: &str) {
    assert_deployment_call(
        call,
        model,
        "http://127.0.0.1:2",
        "sk-first",
        "first-wildcard",
    );
}

#[tokio::test]
async fn skills_routing_selects_deployment_by_id_group_model_and_wildcard() {
    let state = state_for(&load(DOUBLE_WILDCARD_CONFIG));
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_recorded"}"#));
    let ports = ports_for(&state, Arc::clone(&recording));
    let routing = ports.routing.as_ref().unwrap();
    route_model(routing, "executor-deployment").await.unwrap();
    route_model(routing, "messages-test").await.unwrap();
    route_model(routing, "gpt-4o-mini").await.unwrap();
    route_model(routing, "advisor-special").await.unwrap();
    route_model(routing, "advisor-/").await.unwrap();
    let calls = recording.take();
    assert_eq!(calls.len(), 5_usize);
    assert_deployment_call(
        &calls[0],
        "gpt-4o-mini",
        "http://127.0.0.1:1",
        "sk-upstream",
        "executor-deployment",
    );
    assert_deployment_call(
        &calls[1],
        "gpt-4o-mini",
        "http://127.0.0.1:1",
        "sk-upstream",
        "executor-deployment",
    );
    assert_deployment_call(
        &calls[2],
        "gpt-4o-mini",
        "http://127.0.0.1:1",
        "sk-upstream",
        "executor-deployment",
    );
    assert_wildcard_call(&calls[3], "minimax/MiniMax-M2-special");
    assert_wildcard_call(&calls[4], "minimax/MiniMax-M2-/");
    let failure = route_model(routing, "unlisted-model").await.unwrap_err();
    let (status, message, error_type) = error_fields(&failure);
    assert_eq!(status, Some(400_u16));
    assert_eq!(error_type, Some("BadRequestError"));
    assert_eq!(
        message,
        "You passed in model=unlisted-model. There are no healthy deployments for this model"
    );
    assert!(recording.take().is_empty());
}

const ALIAS_GROUP_CONFIG: &str = "model_list:\n  - model_name: \"advisor-*\"\n    litellm_params:\n      model: minimax/MiniMax-M2-*\n      api_base: http://127.0.0.1:2\n      api_key: sk-wildcard\n    model_info:\n      id: wildcard-deployment\n  - model_name: advisor-real\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: http://127.0.0.1:3\n      api_key: sk-real\n    model_info:\n      id: real-deployment\n  - model_name: group-model\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: http://127.0.0.1:4\n      api_key: sk-group\n    model_info:\n      id: group-deployment\nrouter_settings:\n  model_group_alias:\n    advisor-alias: advisor-real\n    quiet-alias: advisor-real\n  routing_groups:\n    - group_name: advisor-special\n      models: [group-model]\n      routing_strategy: simple-shuffle\n    - group_name: group-only\n      models: [group-model]\n      routing_strategy: simple-shuffle\n";

#[tokio::test]
async fn skills_routing_recognizes_and_resolves_alias_and_group_ahead_of_wildcard() {
    let state = state_for(&load(ALIAS_GROUP_CONFIG));
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_selected"}"#));
    let ports = ports_for(&state, Arc::clone(&recording));
    let routing = ports.routing.as_ref().unwrap();
    let transport = AdvisorTransport {
        ports: Arc::downgrade(&ports),
    };
    assert!(transport.serves("quiet-alias"));
    assert!(transport.serves("advisor-alias"));
    assert!(transport.serves("group-only"));
    assert!(transport.serves("advisor-special"));
    route_model(routing, "quiet-alias").await.unwrap();
    route_model(routing, "advisor-alias").await.unwrap();
    route_model(routing, "group-only").await.unwrap();
    route_model(routing, "advisor-special").await.unwrap();
    let calls = recording.take();
    assert_eq!(calls.len(), 4_usize);
    assert_deployment_call(
        &calls[0],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:3",
        "sk-real",
        "real-deployment",
    );
    assert_deployment_call(
        &calls[1],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:3",
        "sk-real",
        "real-deployment",
    );
    assert_deployment_call(
        &calls[2],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:4",
        "sk-group",
        "group-deployment",
    );
    assert_deployment_call(
        &calls[3],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:4",
        "sk-group",
        "group-deployment",
    );
}

fn reservation_config(team: &str) -> String {
    let now = chrono::Utc::now();
    let start = (now - chrono::Duration::minutes(1)).format("%H:%M");
    let end = (now + chrono::Duration::minutes(1)).format("%H:%M");
    format!(
        "model_list:\n  - model_name: advisor-test\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: http://127.0.0.1:2\n      api_key: sk-reserved\n    model_info:\n      id: advisor-deployment\n      access_windows:\n        - {{start: \"{start}\", end: \"{end}\", timezone: UTC, team_ids: [{team}]}}\n  - model_name: \"advisor-*\"\n    litellm_params:\n      model: minimax/MiniMax-M2-*\n      api_base: http://127.0.0.1:3\n      api_key: sk-wildcard\n    model_info:\n      id: wildcard-deployment\n      access_windows:\n        - {{start: \"{start}\", end: \"{end}\", timezone: UTC, team_ids: [{team}]}}\n"
    )
}

#[tokio::test]
async fn skills_routing_reservation_blocks_id_group_and_wildcard_until_team_matches() {
    let state = state_for(&load(&reservation_config("allowed-team")));
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_allowed"}"#));
    let ports = ports_for(&state, Arc::clone(&recording));
    let routing = ports.routing.as_ref().unwrap();
    let id_error = reservation_error(routing, "advisor-deployment", "denied-team").await;
    assert_reserved(&id_error, "minimax/MiniMax-M2");
    let group_error = reservation_error(routing, "advisor-test", "denied-team").await;
    assert_reserved(&group_error, "advisor-test");
    let wildcard_error = reservation_error(routing, "advisor-special", "denied-team").await;
    assert_reserved(&wildcard_error, "advisor-special");
    assert!(recording.take().is_empty());
    let _id = route_for_team(routing, "advisor-deployment", Some("allowed-team"))
        .await
        .unwrap();
    let _group = route_for_team(routing, "advisor-test", Some("allowed-team"))
        .await
        .unwrap();
    let _wildcard = route_for_team(routing, "advisor-special", Some("allowed-team"))
        .await
        .unwrap();
    let calls = recording.take();
    assert_eq!(calls.len(), 3_usize);
    assert_deployment_call(
        &calls[0],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:2",
        "sk-reserved",
        "advisor-deployment",
    );
    assert_deployment_call(
        &calls[1],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:2",
        "sk-reserved",
        "advisor-deployment",
    );
    assert_deployment_call(
        &calls[2],
        "minimax/MiniMax-M2-special",
        "http://127.0.0.1:3",
        "sk-wildcard",
        "wildcard-deployment",
    );
}

const PROVIDER_CONFIG: &str = "model_list:\n  - model_name: advisor-test\n    litellm_params:\n      model: custom-advisor-model\n      custom_llm_provider: minimax\n      api_base: http://127.0.0.1:2\n      api_key: sk-provider\n      timeout: 30\n      temperature: 0.25\n      max_tokens: 99\n      tool_choice: auto\n      tools:\n        - name: deployment_tool\n          description: Configured.\n    model_info:\n      id: provider-deployment\n";

#[tokio::test]
async fn skills_routing_merges_deployment_provider_and_params_preserving_call_args() {
    let state = state_for(&load(PROVIDER_CONFIG));
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_configured"}"#));
    let ports = ports_for(&state, Arc::clone(&recording));
    let routing = ports.routing.as_ref().unwrap();
    let plain = object(
        r#"{"model":"advisor-test","messages":[],"stream":false,"max_tokens":16,"metadata":{}}"#,
    );
    routing.anthropic_messages(plain).await.unwrap();
    let explicit = object(
        r#"{"model":"advisor-test","messages":[],"stream":false,"max_tokens":16,"temperature":0.9,"tool_choice":"none","tools":[{"name":"call_tool"}],"timeout":4,"metadata":{}}"#,
    );
    routing.anthropic_messages(explicit).await.unwrap();
    let request_timeout = object(
        r#"{"model":"advisor-test","messages":[],"stream":false,"request_timeout":12,"metadata":{}}"#,
    );
    routing.anthropic_messages(request_timeout).await.unwrap();
    let calls = recording.take();
    assert_eq!(calls.len(), 3_usize);
    assert_configured_call(&calls[0]);
    assert_explicit_call(&calls[1]);
    assert_request_timeout_call(&calls[2]);
}

fn assert_configured_call(call: &JsonMap) {
    assert_deployment_call(
        call,
        "custom-advisor-model",
        "http://127.0.0.1:2",
        "sk-provider",
        "provider-deployment",
    );
    assert_custom_provider(call, "minimax");
    let value = call_value(call);
    assert_eq!(
        value.pointer("/temperature").and_then(JsonValue::as_f64),
        Some(0.25_f64)
    );
    assert_eq!(
        value.pointer("/max_tokens").and_then(JsonValue::as_i64),
        Some(16_i64)
    );
    assert_eq!(pointer_str(&value, "/tool_choice"), Some("auto"));
    assert_eq!(
        pointer_str(&value, "/tools/0/name"),
        Some("deployment_tool")
    );
    assert_eq!(
        value.pointer("/timeout").and_then(JsonValue::as_f64),
        Some(30.0_f64)
    );
}

fn assert_explicit_call(call: &JsonMap) {
    let value = call_value(call);
    assert_eq!(
        value.pointer("/temperature").and_then(JsonValue::as_f64),
        Some(0.9_f64)
    );
    assert_eq!(pointer_str(&value, "/tool_choice"), Some("none"));
    assert_eq!(
        pointer_str(&value, "/tools/0/name"),
        Some("deployment_tool")
    );
    assert_eq!(pointer_str(&value, "/tools/1/name"), Some("call_tool"));
    assert_eq!(
        value.pointer("/timeout").and_then(JsonValue::as_f64),
        Some(4.0_f64)
    );
}

fn assert_request_timeout_call(call: &JsonMap) {
    let value = call_value(call);
    assert_eq!(
        value.pointer("/timeout").and_then(JsonValue::as_f64),
        Some(12.0_f64)
    );
}

const WILDCARD_PROVIDER_CONFIG: &str = "model_list:\n  - model_name: \"advisor-*\"\n    litellm_params:\n      model: minimax/MiniMax-M2-*\n      api_base: http://127.0.0.1:2\n      api_key: sk-wildcard\n    model_info:\n      id: wildcard-deployment\n  - model_name: inferred-model\n    litellm_params:\n      model: claude-3-haiku-20240307\n      api_base: http://127.0.0.1:3\n      api_key: sk-inferred\n    model_info:\n      id: inferred-deployment\n";

#[tokio::test]
async fn skills_routing_resolves_provider_from_prefix_and_catalog() {
    let state = state_for(&load(WILDCARD_PROVIDER_CONFIG));
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_provider"}"#));
    let ports = ports_for(&state, Arc::clone(&recording));
    let routing = ports.routing.as_ref().unwrap();
    route_model(routing, "advisor-special").await.unwrap();
    route_model(routing, "inferred-model").await.unwrap();
    let calls = recording.take();
    assert_eq!(calls.len(), 2_usize);
    assert_deployment_call(
        &calls[0],
        "minimax/MiniMax-M2-special",
        "http://127.0.0.1:2",
        "sk-wildcard",
        "wildcard-deployment",
    );
    assert_custom_provider(&calls[0], "minimax");
    assert_deployment_call(
        &calls[1],
        "claude-3-haiku-20240307",
        "http://127.0.0.1:3",
        "sk-inferred",
        "inferred-deployment",
    );
    assert_custom_provider(&calls[1], "anthropic");
}

const FALLBACK_CONFIG: &str = "model_list:\n  - model_name: advisor-test\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: http://127.0.0.1:2\n      api_key: sk-first\n    model_info:\n      id: advisor-deployment\n  - model_name: advisor-fallback\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: http://127.0.0.1:3\n      api_key: sk-fallback\n    model_info:\n      id: fallback-deployment\nrouter_settings:\n  num_retries: 0\n  fallbacks:\n    - advisor-test: [advisor-fallback]\n";

#[tokio::test]
async fn skills_routing_falls_back_to_configured_advisor_endpoint() {
    let state = state_for(&load(FALLBACK_CONFIG));
    let dispatch = Arc::new(EndpointDispatch::new(
        &["sk-first"],
        500,
        None,
        r#"{"id":"msg_fallback"}"#,
        None,
    ));
    let ports = ports_for(&state, Arc::clone(&dispatch));
    let routing = ports.routing.as_ref().unwrap();
    let outcome = route_model(routing, "advisor-test").await.unwrap();
    let MessagesOutcome::Message { body, .. } = outcome else {
        panic!("the fallback endpoint did not answer a message");
    };
    assert_eq!(
        pointer_str(&JsonValue::Object(body), "/id"),
        Some("msg_fallback")
    );
    let calls = dispatch.take();
    assert_eq!(calls.len(), 2_usize);
    assert_deployment_call(
        &calls[0],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:2",
        "sk-first",
        "advisor-deployment",
    );
    assert_deployment_call(
        &calls[1],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:3",
        "sk-fallback",
        "fallback-deployment",
    );
}

#[tokio::test]
async fn skills_routing_answers_the_latest_fallback_failure() {
    let state = state_for(&load(FALLBACK_CONFIG));
    let dispatch = Arc::new(EndpointDispatch::new(
        &["sk-first", "sk-fallback"],
        500,
        None,
        r#"{"id":"msg_never"}"#,
        None,
    ));
    let ports = ports_for(&state, Arc::clone(&dispatch));
    let routing = ports.routing.as_ref().unwrap();
    let Err(error) = route_model(routing, "advisor-test").await else {
        panic!("a failing fallback endpoint answered a message");
    };
    let (status, message, _error_type) = error_fields(&error);
    assert_eq!(status, Some(500_u16));
    assert_eq!(message, "endpoint sk-fallback failed");
    let calls = dispatch.take();
    assert_eq!(calls.len(), 2_usize);
    assert_deployment_call(
        &calls[1],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:3",
        "sk-fallback",
        "fallback-deployment",
    );
}

const RETRY_CONFIG: &str = "model_list:\n  - model_name: advisor-test\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: http://127.0.0.1:2\n      api_key: sk-retry\n    model_info:\n      id: advisor-deployment\nrouter_settings:\n  num_retries: 2\n";

fn retry_state() -> Arc<ServerState> {
    let environment = BTreeMap::from([
        (String::from("INITIAL_RETRY_DELAY"), String::from("0")),
        (String::from("JITTER"), String::from("0")),
    ]);
    state_for(&load_with_environment(RETRY_CONFIG, environment))
}

#[tokio::test]
async fn skills_routing_retries_failed_advisor_call_then_succeeds() {
    let state = retry_state();
    let dispatch = Arc::new(EndpointDispatch::new(
        &["sk-retry"],
        500,
        Some("InternalServerError"),
        r#"{"id":"msg_retried"}"#,
        Some(1),
    ));
    let ports = ports_for(&state, Arc::clone(&dispatch));
    let routing = ports.routing.as_ref().unwrap();
    let outcome = route_model(routing, "advisor-test").await.unwrap();
    let MessagesOutcome::Message { body, .. } = outcome else {
        panic!("the retried endpoint did not answer a message");
    };
    assert_eq!(
        pointer_str(&JsonValue::Object(body), "/id"),
        Some("msg_retried")
    );
    let calls = dispatch.take();
    assert_eq!(calls.len(), 2_usize);
    assert_deployment_call(
        &calls[0],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:2",
        "sk-retry",
        "advisor-deployment",
    );
    assert_deployment_call(
        &calls[1],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:2",
        "sk-retry",
        "advisor-deployment",
    );
}

#[tokio::test]
async fn skills_routing_retries_up_to_the_router_count_on_retryable_failures() {
    let state = retry_state();
    let dispatch = Arc::new(EndpointDispatch::new(
        &["sk-retry"],
        500,
        Some("InternalServerError"),
        r#"{"id":"msg_unused"}"#,
        None,
    ));
    let ports = ports_for(&state, Arc::clone(&dispatch));
    let routing = ports.routing.as_ref().unwrap();
    let Err(error) = route_model(routing, "advisor-test").await else {
        panic!("a failing endpoint answered a message");
    };
    let (status, message, _error_type) = error_fields(&error);
    assert_eq!(status, Some(500_u16));
    assert_eq!(message, "endpoint sk-retry failed");
    assert_eq!(dispatch.take().len(), 3_usize);
}

#[tokio::test]
async fn skills_routing_stops_retrying_when_a_retry_is_not_retryable() {
    let state = retry_state();
    let dispatch = Arc::new(
        EndpointDispatch::new(
            &["sk-retry"],
            500,
            Some("InternalServerError"),
            r#"{"id":"msg_unused"}"#,
            None,
        )
        .with_later_failure(404, Some("NotFoundError")),
    );
    let ports = ports_for(&state, Arc::clone(&dispatch));
    let routing = ports.routing.as_ref().unwrap();
    let Err(error) = route_model(routing, "advisor-test").await else {
        panic!("a failing endpoint answered a message");
    };
    let (status, message, _error_type) = error_fields(&error);
    assert_eq!(status, Some(404_u16));
    assert_eq!(message, "endpoint sk-retry failed");
    assert_eq!(dispatch.take().len(), 2_usize);
}

#[tokio::test]
async fn skills_routing_does_not_retry_a_non_retryable_first_failure() {
    let state = retry_state();
    let dispatch = Arc::new(EndpointDispatch::new(
        &["sk-retry"],
        404,
        Some("NotFoundError"),
        r#"{"id":"msg_unused"}"#,
        None,
    ));
    let ports = ports_for(&state, Arc::clone(&dispatch));
    let routing = ports.routing.as_ref().unwrap();
    let Err(error) = route_model(routing, "advisor-test").await else {
        panic!("a failing endpoint answered a message");
    };
    let (status, message, _error_type) = error_fields(&error);
    assert_eq!(status, Some(404_u16));
    assert_eq!(message, "endpoint sk-retry failed");
    assert_eq!(dispatch.take().len(), 1_usize);
}

const CHAIN_CONFIG: &str = "model_list:\n  - model_name: advisor-test\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: http://127.0.0.1:2\n      api_key: sk-first\n    model_info:\n      id: advisor-deployment\n  - model_name: advisor-context\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: http://127.0.0.1:3\n      api_key: sk-context\n    model_info:\n      id: context-deployment\n  - model_name: advisor-policy\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: http://127.0.0.1:4\n      api_key: sk-policy\n    model_info:\n      id: policy-deployment\nrouter_settings:\n  num_retries: 0\n  fallbacks:\n    - advisor-test: [advisor-policy]\n  context_window_fallbacks:\n    - advisor-test: [advisor-context]\n  content_policy_fallbacks:\n    - advisor-test: [advisor-policy]\n";

#[tokio::test]
async fn skills_routing_selects_context_and_content_policy_fallback_chains() {
    let state = state_for(&load(CHAIN_CONFIG));
    let context = Arc::new(EndpointDispatch::new(
        &["sk-first"],
        500,
        Some("ContextWindowExceededError"),
        r#"{"id":"msg_context"}"#,
        None,
    ));
    let ports = ports_for(&state, Arc::clone(&context));
    let routing = ports.routing.as_ref().unwrap();
    route_model(routing, "advisor-test").await.unwrap();
    let context_calls = context.take();
    assert_eq!(context_calls.len(), 2_usize);
    assert_deployment_call(
        &context_calls[1],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:3",
        "sk-context",
        "context-deployment",
    );
    let policy = Arc::new(EndpointDispatch::new(
        &["sk-first"],
        500,
        Some("ContentPolicyViolationError"),
        r#"{"id":"msg_policy"}"#,
        None,
    ));
    let policy_ports = ports_for(&state, Arc::clone(&policy));
    let policy_routing = policy_ports.routing.as_ref().unwrap();
    route_model(policy_routing, "advisor-test").await.unwrap();
    let policy_calls = policy.take();
    assert_eq!(policy_calls.len(), 2_usize);
    assert_deployment_call(
        &policy_calls[1],
        "minimax/MiniMax-M2",
        "http://127.0.0.1:4",
        "sk-policy",
        "policy-deployment",
    );
}

#[tokio::test]
async fn skills_routing_disable_fallbacks_stops_after_the_first_failure() {
    let state = state_for(&load(FALLBACK_CONFIG));
    let dispatch = Arc::new(EndpointDispatch::new(
        &["sk-first"],
        500,
        None,
        r#"{"id":"msg_fallback"}"#,
        None,
    ));
    let ports = ports_for(&state, Arc::clone(&dispatch));
    let routing = ports.routing.as_ref().unwrap();
    let data = object(
        r#"{"model":"advisor-test","messages":[],"stream":false,"max_tokens":16,"disable_fallbacks":true,"metadata":{}}"#,
    );
    let Err(error) = routing.anthropic_messages(data).await else {
        panic!("disabled fallbacks answered a message");
    };
    let (_status, message, _error_type) = error_fields(&error);
    assert_eq!(message, "endpoint sk-first failed");
    assert_eq!(dispatch.take().len(), 1_usize);
}

#[tokio::test]
async fn skills_routing_writes_model_info_over_non_objects() {
    let state = state_for(&load(UNQUALIFIED_CONFIG));
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_meta"}"#));
    let ports = ports_for(&state, Arc::clone(&recording));
    let routing = ports.routing.as_ref().unwrap();
    let plain = object(r#"{"model":"messages-test","litellm_metadata":"not-an-object"}"#);
    routing.anthropic_messages(plain).await.unwrap();
    let nested =
        object(r#"{"model":"messages-test","litellm_metadata":{"model_info":"not-an-object"}}"#);
    routing.anthropic_messages(nested).await.unwrap();
    let calls = recording.take();
    assert_eq!(calls.len(), 2_usize);
    let first = call_value(&calls[0]);
    assert_eq!(
        pointer_str(&first, "/litellm_metadata/model_info/id"),
        Some(state.executor.deployments[0].model_id.as_str())
    );
    let second = call_value(&calls[1]);
    assert_eq!(
        pointer_str(&second, "/litellm_metadata/model_info/id"),
        Some(state.executor.deployments[0].model_id.as_str())
    );
}
