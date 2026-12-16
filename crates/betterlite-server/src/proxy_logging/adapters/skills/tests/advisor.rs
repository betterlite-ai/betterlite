use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_advisor::sub_call::{AdvisorSubCall, AdvisorSubCalls as _};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;

use super::super::advisor::{AdvisorPorts, AdvisorTransport};
use super::support::empty_config;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::routes::tests::state_for;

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
