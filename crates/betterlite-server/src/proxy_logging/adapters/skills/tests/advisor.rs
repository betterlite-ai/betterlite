use std::collections::BTreeMap;
use std::mem::take;
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_advisor::sub_call::{AdvisorSubCall, AdvisorSubCalls as _};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::skills::wiring::messages::MessagesDispatchService as _;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::StreamExt as _;
use futures_util::stream::empty;
use indexmap::IndexMap;
use secrecy::SecretString;

use super::super::advisor::{AdvisorPorts, AdvisorTransport};
use super::super::messages::MessagesDispatchAdapter;
use super::support::dispatch_input;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::ItemStream;

// a full reply with the given body and no hidden fields
fn message(body: JsonMap) -> MessagesOutcome {
    MessagesOutcome::Message {
        body,
        hidden: JsonMap::new(),
    }
}

struct BodyDispatch {
    body: JsonMap,
}

#[async_trait]
impl MessagesDispatch for BodyDispatch {
    async fn dispatch(
        &self,
        _data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        Ok(message(self.body.clone()))
    }
}

// answers every dispatch with the failure the test gives it
struct FailingDispatch {
    failure: CallFailure,
}

#[async_trait]
impl MessagesDispatch for FailingDispatch {
    async fn dispatch(
        &self,
        _data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        Err(MessagesCallError::Call(Box::new(self.failure.clone())))
    }
}

struct MissingModelDispatch;

#[async_trait]
impl MessagesDispatch for MissingModelDispatch {
    async fn dispatch(
        &self,
        _data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        Err(MessagesCallError::MissingModel)
    }
}

struct StreamingDispatch;

fn streaming_outcome() -> MessagesOutcome {
    let items: ItemStream = empty().boxed();
    MessagesOutcome::Stream {
        source: SharedSource {
            items,
            snapshot: None,
            buffered: None,
        },
        hidden: JsonMap::new(),
    }
}

#[async_trait]
impl MessagesDispatch for StreamingDispatch {
    async fn dispatch(
        &self,
        _data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        Ok(streaming_outcome())
    }
}

struct RecordingDispatch {
    body: JsonMap,
    calls: Mutex<Vec<JsonMap>>,
}

impl RecordingDispatch {
    fn new(body: &str) -> Self {
        Self {
            body: serde_json::from_str(body).unwrap(),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn take(&self) -> Vec<JsonMap> {
        let mut calls = self.calls.lock().unwrap();
        take(&mut calls)
    }

    fn record(&self, data: JsonMap) -> MessagesOutcome {
        self.calls.lock().unwrap().push(data);
        message(self.body.clone())
    }
}

#[async_trait]
impl MessagesDispatch for RecordingDispatch {
    async fn dispatch(
        &self,
        data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        Ok(self.record(data))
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

fn ports_for<D>(concrete: Arc<D>) -> Arc<AdvisorPorts>
where
    D: MessagesDispatch + 'static,
{
    let dispatch: Arc<dyn MessagesDispatch> = concrete;
    Arc::new(AdvisorPorts { dispatch })
}

fn call_value(call: &JsonMap) -> JsonValue {
    JsonValue::Object(call.clone())
}

fn pointer_str<'value>(value: &'value JsonValue, pointer: &str) -> Option<&'value str> {
    value.pointer(pointer).and_then(JsonValue::as_str)
}

fn assert_request_only(call: &JsonMap, model: &str) {
    let value = call_value(call);
    assert_eq!(pointer_str(&value, "/model"), Some(model));
    assert!(value.pointer("/api_base").is_none());
    assert!(value.pointer("/api_key").is_none());
    assert!(value.pointer("/litellm_metadata").is_none());
}

async fn send_dispatch(adapter: &MessagesDispatchAdapter, model: &str) {
    let mut input = dispatch_input("http://127.0.0.1:1", false);
    let request = input.request.as_mut().unwrap();
    request.model = model.to_owned();
    request.api_base = None;
    request.api_key = None;
    adapter.dispatch(input).await.unwrap();
}

#[tokio::test]
async fn skills_advisor_transport_direct_returns_the_reply_body() {
    let body: JsonMap = serde_json::from_str(r#"{"id":"msg_direct"}"#).unwrap();
    let expected = serde_json::from_value::<Json>(JsonValue::Object(body.clone())).unwrap();
    let ports = Arc::new(AdvisorPorts {
        dispatch: Arc::new(BodyDispatch { body }),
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
        dispatch: Arc::new(FailingDispatch {
            failure: CallFailure {
                status: Some(429_u16),
                message: String::from("slow down"),
                error_type: None,
                param: Some(String::from("messages")),
                headers: BTreeMap::new(),
                timeout: None,
                cooldown: None,
                provider_headers: None,
            },
        }),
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
async fn skills_advisor_transport_translates_missing_model_failure() {
    let ports = Arc::new(AdvisorPorts {
        dispatch: Arc::new(MissingModelDispatch),
    });
    let transport = AdvisorTransport {
        ports: Arc::downgrade(&ports),
    };
    let kwargs: IndexMap<String, Json> = IndexMap::new();
    let error = transport.executor(sample_call(&kwargs)).await.unwrap_err();
    let MessagesExecuteError::Raised(raised) = error else {
        panic!("the advisor transport did not raise an advisor error");
    };
    assert_eq!(raised.class, "invalid_request_error");
    assert_eq!(raised.message, "model is a required field");
    assert_eq!(raised.status, Some(400_u16));
    assert!(raised.param.is_none());
    assert!(raised.kind.is_none());
    assert!(raised.code.is_none());
}

#[tokio::test]
async fn skills_advisor_transport_refuses_a_streaming_outcome() {
    let ports = Arc::new(AdvisorPorts {
        dispatch: Arc::new(StreamingDispatch),
    });
    let transport = AdvisorTransport {
        ports: Arc::downgrade(&ports),
    };
    let kwargs: IndexMap<String, Json> = IndexMap::new();
    let error = transport.executor(sample_call(&kwargs)).await.unwrap_err();
    let MessagesExecuteError::Raised(raised) = error else {
        panic!("the advisor transport did not raise an advisor error");
    };
    assert_eq!(raised.class, "InternalServerError");
    assert_eq!(
        raised.message,
        "the advisor sub-call answered with a stream"
    );
    assert_eq!(raised.status, Some(500_u16));
    assert!(raised.param.is_none());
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

#[tokio::test]
async fn skills_advisor_transport_forwards_executor_and_routed_calls() {
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_recorded"}"#));
    let ports = ports_for(Arc::clone(&recording));
    let transport = AdvisorTransport {
        ports: Arc::downgrade(&ports),
    };
    let kwargs: IndexMap<String, Json> = IndexMap::new();
    let expected = serde_json::from_str::<Json>(r#"{"id":"msg_recorded"}"#).unwrap();
    assert_eq!(
        transport.executor(sample_call(&kwargs)).await.unwrap(),
        expected
    );
    assert_eq!(
        transport.routed(sample_call(&kwargs)).await.unwrap(),
        expected
    );
    let calls = recording.take();
    assert_eq!(calls.len(), 2_usize);
    assert_request_only(&calls[0], "advisor-test");
    assert_request_only(&calls[1], "advisor-test");
    assert_eq!(calls[0].get("max_tokens"), Some(&JsonValue::from(16_i64)));
    assert_eq!(calls[1].get("max_tokens"), Some(&JsonValue::from(16_i64)));
    assert_eq!(calls[0].get("stream"), Some(&JsonValue::Bool(false)));
    assert_eq!(calls[1].get("stream"), Some(&JsonValue::Bool(false)));
}

#[tokio::test]
async fn skills_advisor_transport_forwards_direct_credentials() {
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_recorded"}"#));
    let ports = ports_for(Arc::clone(&recording));
    let transport = AdvisorTransport {
        ports: Arc::downgrade(&ports),
    };
    let kwargs: IndexMap<String, Json> = IndexMap::new();
    let expected = serde_json::from_str::<Json>(r#"{"id":"msg_recorded"}"#).unwrap();
    let key = SecretString::from("sk-direct");
    let mut direct = sample_call(&kwargs);
    direct.api_key = Some(&key);
    direct.api_base = Some("http://127.0.0.1:9");
    direct.custom_llm_provider = Some("minimax");
    assert_eq!(transport.direct(direct).await.unwrap(), expected);
    let calls = recording.take();
    assert_eq!(calls.len(), 1_usize);
    let call = &calls[0];
    assert_eq!(
        call.get("api_key"),
        Some(&JsonValue::String(String::from("sk-direct")))
    );
    assert_eq!(
        call.get("api_base"),
        Some(&JsonValue::String(String::from("http://127.0.0.1:9")))
    );
    assert_eq!(
        call.get("custom_llm_provider"),
        Some(&JsonValue::String(String::from("minimax")))
    );
    assert_eq!(
        pointer_str(&call_value(call), "/model"),
        Some("advisor-test")
    );
}

#[tokio::test]
async fn skills_dispatch_sends_request_model_without_router_selection() {
    let recording = Arc::new(RecordingDispatch::new(r#"{"id":"msg_recorded"}"#));
    let ports = ports_for(Arc::clone(&recording));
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
