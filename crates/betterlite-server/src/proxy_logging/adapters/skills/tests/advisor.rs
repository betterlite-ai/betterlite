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
use indexmap::IndexMap;

use super::super::advisor::{AdvisorPorts, AdvisorTransport};
use super::super::messages::MessagesDispatchAdapter;
use super::super::routing::SkillsRouting;
use super::support::{anthropic_config, dispatch_input, empty_config, load, object};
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

#[tokio::test]
async fn skills_advisor_transport_direct_returns_the_reply_body() {
    let body: JsonMap = serde_json::from_str(r#"{"id":"msg_direct"}"#).unwrap();
    let expected = serde_json::from_value::<Json>(JsonValue::Object(body.clone())).unwrap();
    let state = state_for(&empty_config());
    let ports = Arc::new(AdvisorPorts {
        dispatch: Arc::new(BodyDispatch { body }),
        routing: None,
        executor: Arc::clone(&state.executor),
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
    let state = state_for(&empty_config());
    let ports = Arc::new(AdvisorPorts {
        dispatch: Arc::new(FailingDispatch),
        routing: None,
        executor: Arc::clone(&state.executor),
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

fn recording_ports(
    state: &Arc<ServerState>,
    recording: &Arc<RecordingDispatch>,
) -> Arc<AdvisorPorts> {
    let dispatch: Arc<dyn MessagesDispatch> = recording.clone();
    let routing = SkillsRouting::new(Arc::clone(&state.executor), recording.clone());
    Arc::new(AdvisorPorts {
        dispatch,
        routing: Some(routing),
        executor: Arc::clone(&state.executor),
    })
}

async fn record_dispatch(adapter: &MessagesDispatchAdapter, model: &str) {
    let mut input = dispatch_input("http://127.0.0.1:1", false);
    let request = input.request.as_mut().unwrap();
    request.model = model.to_owned();
    request.api_base = None;
    request.api_key = None;
    adapter.dispatch(input).await.unwrap();
}

fn call_value(call: &JsonMap) -> JsonValue {
    JsonValue::Object(call.clone())
}

#[tokio::test]
async fn skills_dispatch_routes_unqualified_deployment_and_unknown_model() {
    let state = state_for(&load(UNQUALIFIED_CONFIG));
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_recorded"}"#));
    let ports = recording_ports(&state, &recording);
    let adapter = MessagesDispatchAdapter {
        ports: Arc::clone(&ports),
    };
    record_dispatch(&adapter, "gpt-4o-mini").await;
    record_dispatch(&adapter, "messages-test").await;
    record_dispatch(&adapter, "executor-deployment").await;
    record_dispatch(&adapter, "unlisted-model").await;
    let calls = recording.take();
    assert_eq!(calls.len(), 4_usize);
    let by_model = call_value(&calls[0]);
    assert_eq!(
        by_model.pointer("/model").and_then(JsonValue::as_str),
        Some("gpt-4o-mini")
    );
    assert_eq!(
        by_model.pointer("/api_base").and_then(JsonValue::as_str),
        Some("http://127.0.0.1:1")
    );
    assert_eq!(
        by_model.pointer("/api_key").and_then(JsonValue::as_str),
        Some("sk-upstream")
    );
    assert_eq!(
        by_model.pointer("/timeout").and_then(JsonValue::as_f64),
        Some(state.executor.deployments[0].timeout_seconds)
    );
    assert_eq!(
        by_model
            .pointer("/litellm_metadata/model_info/id")
            .and_then(JsonValue::as_str),
        Some("executor-deployment")
    );
    let by_group = call_value(&calls[1]);
    assert_eq!(
        by_group.pointer("/model").and_then(JsonValue::as_str),
        Some("gpt-4o-mini")
    );
    assert_eq!(
        by_group
            .pointer("/litellm_metadata/model_info/id")
            .and_then(JsonValue::as_str),
        Some("executor-deployment")
    );
    let by_id = call_value(&calls[2]);
    assert_eq!(
        by_id.pointer("/model").and_then(JsonValue::as_str),
        Some("gpt-4o-mini")
    );
    assert_eq!(
        by_id.pointer("/api_base").and_then(JsonValue::as_str),
        Some("http://127.0.0.1:1")
    );
    assert_eq!(
        by_id
            .pointer("/litellm_metadata/model_info/id")
            .and_then(JsonValue::as_str),
        Some("executor-deployment")
    );
    let direct = call_value(&calls[3]);
    assert_eq!(
        direct.pointer("/model").and_then(JsonValue::as_str),
        Some("unlisted-model")
    );
    assert!(direct.pointer("/api_base").is_none());
    assert!(direct.pointer("/api_key").is_none());
}

#[tokio::test]
async fn skills_dispatch_routes_wildcard_pattern_and_slash_edge() {
    let state = state_for(&load(DOUBLE_WILDCARD_CONFIG));
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_recorded"}"#));
    let ports = recording_ports(&state, &recording);
    let adapter = MessagesDispatchAdapter {
        ports: Arc::clone(&ports),
    };
    record_dispatch(&adapter, "advisor-special").await;
    record_dispatch(&adapter, "advisor-/").await;
    let calls = recording.take();
    assert_eq!(calls.len(), 2_usize);
    let routed = call_value(&calls[0]);
    assert_eq!(
        routed.pointer("/model").and_then(JsonValue::as_str),
        Some("minimax/MiniMax-M2-special")
    );
    assert_eq!(
        routed.pointer("/api_base").and_then(JsonValue::as_str),
        Some("http://127.0.0.1:2")
    );
    assert_eq!(
        routed.pointer("/api_key").and_then(JsonValue::as_str),
        Some("sk-first")
    );
    assert_eq!(
        routed
            .pointer("/litellm_metadata/model_info/id")
            .and_then(JsonValue::as_str),
        Some("first-wildcard")
    );
    let slash = call_value(&calls[1]);
    assert_eq!(
        slash.pointer("/model").and_then(JsonValue::as_str),
        Some("minimax/MiniMax-M2-/")
    );
    assert_eq!(
        slash.pointer("/api_base").and_then(JsonValue::as_str),
        Some("http://127.0.0.1:2")
    );
    assert_eq!(
        slash.pointer("/api_key").and_then(JsonValue::as_str),
        Some("sk-first")
    );
    assert_eq!(
        slash
            .pointer("/litellm_metadata/model_info/id")
            .and_then(JsonValue::as_str),
        Some("first-wildcard")
    );
    let mut timeout_match = JsonMap::new();
    timeout_match.insert(
        String::from("timeout"),
        JsonValue::from(state.executor.deployments[0].timeout_seconds),
    );
    let no_conflicts = ports.transport_conflicts(&timeout_match, "advisor-special", false);
    assert!(no_conflicts.is_empty());
    let conflicting =
        object(r#"{"api_base":"http://127.0.0.1:9","api_key":"sk-other","timeout":1}"#);
    let conflicts = ports.transport_conflicts(&conflicting, "advisor-special", false);
    assert_eq!(conflicts, vec!["api_base", "api_key", "timeout"]);
    let specific = ports.transport_conflicts(&conflicting, "advisor-special", true);
    assert!(specific.is_empty());
}

#[tokio::test]
async fn skills_routing_writes_model_info_over_non_objects() {
    let state = state_for(&anthropic_config("http://127.0.0.1:1"));
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_meta"}"#));
    let ports = recording_ports(&state, &recording);
    let routing = ports.routing.as_ref().unwrap();
    let plain = object(r#"{"model":"messages-test","litellm_metadata":"not-an-object"}"#);
    routing.anthropic_messages(plain, false).await.unwrap();
    let nested =
        object(r#"{"model":"messages-test","litellm_metadata":{"model_info":"not-an-object"}}"#);
    routing.anthropic_messages(nested, false).await.unwrap();
    let calls = recording.take();
    assert_eq!(calls.len(), 2_usize);
    let first = call_value(&calls[0]);
    assert_eq!(
        first
            .pointer("/litellm_metadata/model_info/id")
            .and_then(JsonValue::as_str),
        Some(state.executor.deployments[0].model_id.as_str())
    );
    let second = call_value(&calls[1]);
    assert_eq!(
        second
            .pointer("/litellm_metadata/model_info/id")
            .and_then(JsonValue::as_str),
        Some(state.executor.deployments[0].model_id.as_str())
    );
}
