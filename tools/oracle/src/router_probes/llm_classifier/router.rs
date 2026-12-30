use std::collections::VecDeque;
use std::str::FromStr as _;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_error::error::details::{TimeoutDetails, TimeoutStatus};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_router::classifier_verdict::call::RequestKwargs;
use betterlite_router_ports::classifier_ports::ClassifierRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Number;
use tokio::sync::Notify;

use crate::router_probes::error::OperationError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Leg {
    Acompletion,
    Aresponses,
}

// one scripted router answer: the reply text and its price, a timeout, or with no text a failure
#[derive(Debug, Clone, Default)]
pub(crate) struct Scripted {
    pub(crate) content: Option<String>,
    pub(crate) cost: Option<String>,
    pub(crate) timeout: bool,
    pub(crate) hang: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct RecordedCall {
    leg: Leg,
    request: RequestMap,
}

// the keywords the classifier sent, as the Python probe's patched router method receives them
#[derive(Deserialize)]
pub(crate) struct RouterRequest {
    pub(crate) model: String,
    stream: bool,
    timeout: f64,
    num_retries: u32,
    disable_fallbacks: bool,
    pub(crate) metadata: RequestKwargs,
    pub(crate) proxy_server_request: Json,
    pub(crate) turn_off_message_logging: Option<bool>,
    #[serde(default)]
    pub(crate) messages: Vec<ChatMessage>,
    #[serde(default)]
    pub(crate) input: Vec<Json>,
    reasoning_effort: Option<String>,
    max_tokens: Option<u32>,
    max_output_tokens: Option<u32>,
    pub(crate) litellm_session_id: Option<String>,
    litellm_trace_id: Option<String>,
}

// the router call itself: its leg, its controls, its output limit and every keyword it carried
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RouterFacts {
    leg: Leg,
    stream: bool,
    timeout: String,
    num_retries: u32,
    disable_fallbacks: bool,
    max_tokens: Option<u32>,
    max_output_tokens: Option<u32>,
    reasoning_effort: Option<String>,
    trace_id: Option<String>,
    keys: Vec<String>,
}

impl RecordedCall {
    pub(crate) fn read(&self) -> Result<(RouterRequest, RouterFacts), OperationError> {
        let request: RouterRequest = serde_json::to_value(&self.request)
            .and_then(serde_json::from_value)
            .map_err(|error| OperationError::InvalidRequest {
                message: error.to_string(),
            })?;
        let mut keys: Vec<String> = self.request.keys().cloned().collect();
        keys.sort();
        let facts = RouterFacts {
            leg: self.leg,
            stream: request.stream,
            timeout: format!("{:.3}", request.timeout),
            num_retries: request.num_retries,
            disable_fallbacks: request.disable_fallbacks,
            max_tokens: request.max_tokens,
            max_output_tokens: request.max_output_tokens,
            reasoning_effort: request.reasoning_effort.clone(),
            trace_id: request.litellm_trace_id.clone(),
            keys,
        };
        Ok((request, facts))
    }
}

// the router a probed classifier belongs to: it records each request and answers from the case's script
pub(crate) struct ScriptedRouter {
    script: Mutex<VecDeque<Scripted>>,
    calls: Mutex<Vec<RecordedCall>>,
    pub(crate) release: Notify,
}

impl ScriptedRouter {
    pub(crate) fn new(script: Vec<Scripted>) -> Self {
        Self {
            script: Mutex::new(VecDeque::from(script)),
            calls: Mutex::new(Vec::new()),
            release: Notify::new(),
        }
    }

    pub(crate) fn calls(&self) -> Vec<RecordedCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    // the reply text and the price the case scripted for this call
    async fn answer(
        &self,
        leg: Leg,
        request: RequestMap,
    ) -> Result<(String, Option<String>), ErrorClass> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedCall { leg, request });
        let scripted = self
            .script
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_default();
        if scripted.hang {
            self.release.notified().await;
        }
        if scripted.timeout {
            return Err(ErrorClass::Timeout(Box::new(TimeoutDetails {
                context: ErrorContext {
                    message: "the classifier call timed out".to_owned(),
                    model: None,
                    provider: None,
                    max_retries: None,
                    num_retries: None,
                    body_type: None,
                    body_param: None,
                    body_code: None,
                },
                original_status: TimeoutStatus::default(),
            })));
        }
        let Some(content) = scripted.content else {
            return Err(plain_error("the scripted classifier failed"));
        };
        Ok((content, scripted.cost))
    }
}

#[async_trait]
impl ClassifierRouter for ScriptedRouter {
    async fn acompletion(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let (content, cost) = self
            .answer(Leg::Acompletion, request)
            .await
            .map_err(RouterError::from)?;
        let mut message = IndexMap::new();
        message.insert("role".to_owned(), Json::Text("assistant".to_owned()));
        message.insert("content".to_owned(), Json::Text(content));
        let mut choice = IndexMap::new();
        choice.insert("message".to_owned(), Json::Object(message));
        let mut body = IndexMap::new();
        body.insert("choices".to_owned(), Json::List(vec![Json::Object(choice)]));
        body.insert("_hidden_params".to_owned(), hidden(cost));
        Ok(AsyncAnswer::Response(Box::new(Json::Object(body))))
    }

    async fn aresponses(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        let (content, cost) = self
            .answer(Leg::Aresponses, request)
            .await
            .map_err(GenericError::from)?;
        let mut part = IndexMap::new();
        part.insert("type".to_owned(), Json::Text("output_text".to_owned()));
        part.insert("text".to_owned(), Json::Text(content));
        let mut item = IndexMap::new();
        item.insert("type".to_owned(), Json::Text("message".to_owned()));
        item.insert("content".to_owned(), Json::List(vec![Json::Object(part)]));
        let mut body = IndexMap::new();
        body.insert("output".to_owned(), Json::List(vec![Json::Object(item)]));
        body.insert("_hidden_params".to_owned(), hidden(cost));
        Ok(GenericOutcome::Json(Json::Object(body)))
    }
}

// The scripted cost is a string in YAML, but the classifier accepts only a number.
fn hidden(cost: Option<String>) -> Json {
    let mut hidden = IndexMap::new();
    if let Some(price) = cost.and_then(|text| Number::from_str(&text).ok()) {
        hidden.insert("response_cost".to_owned(), Json::Number(price));
    }
    Json::Object(hidden)
}
