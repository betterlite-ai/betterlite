use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::chat::first_message::first_message_has_content;
use betterlite_error::envelope::EnvelopeError;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_models::prompt_contracts::PromptParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use secrecy::SecretString;
use thiserror::Error;
use tokio::sync::OnceCell;

use self::options::provider_request;
use super::intake::routed_deployment;
use super::streaming::ChatCalls;
use super::{CallContext, ChatRouteState, ErrorLayer, PreparedChat, execute_chat};
use crate::api::request_intake::IntakeCaller;
use crate::app::inference::chat_stream::stream_caller;
use crate::app::inference::pre_call::pre_call_step;
use crate::auth::request_body_safety::request_model;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput};
use crate::server::error::ChatCallsError;
use crate::state::ServerState;

#[derive(Error)]
pub(crate) enum ExecutionError {
    #[error("chat transport is unavailable")]
    Calls(#[source] Box<ChatCallsError>),
    #[error("chat error handling is unavailable")]
    Envelope(#[from] EnvelopeError),
    #[error("chat setup failed")]
    Setup(#[source] Arc<Self>),
    #[error("could not load the prompt caller")]
    Key(#[from] AuthError),
    #[error("prompt pre-call failed")]
    PreCall(#[source] Box<PreCallError>),
    #[error("could not encode the chat request")]
    Encode(#[from] serde_json::Error),
    #[error("invalid or unsupported prompt parameter: {name}")]
    Parameter { name: &'static str },
    #[error("invalid chat parameter: {name}")]
    Request {
        name: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("missing pre-call identifier")]
    MissingId,
}

impl fmt::Debug for ExecutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

pub(crate) struct Execution {
    chat: Result<ChatRouteState, Arc<ExecutionError>>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
}

impl Execution {
    pub(crate) fn new(server: &Arc<ServerState>) -> Self {
        let chat = chat_state(server).map_err(Arc::new);
        Self {
            chat,
            step: pre_call_step(server),
        }
    }

    pub(crate) async fn run(
        &self,
        caller: &IntakeCaller,
        parts: &Parts,
        data: &PromptParams,
    ) -> Result<Response, ExecutionError> {
        let started = Instant::now();
        let chat = self
            .chat
            .as_ref()
            .map_err(|source| ExecutionError::Setup(Arc::clone(source)))?;
        let source_key = parts
            .extensions
            .get::<UserAPIKeyAuth>()
            .or_else(|| caller.auth.as_ref()?.principal.source_key.0.as_ref());
        let key = default_management_auth(source_key)?;
        let output = self
            .step
            .pre_call(PreCallInput {
                data: serde_json::from_slice(&serde_json::to_vec(data)?)?,
                request: parts,
                key: &key,
                route_type: RouteType::Completion,
                version: None,
                model: None,
                skip_guardrails: false,
            })
            .await
            .map_err(|error| ExecutionError::PreCall(Box::new(error)))?;
        send(chat, caller, data, output.data, started).await
    }
}

async fn send(
    chat: &ChatRouteState,
    caller: &IntakeCaller,
    original: &PromptParams,
    mut data: Object,
    started: Instant,
) -> Result<Response, ExecutionError> {
    let id = data
        .remove("litellm_call_id")
        .ok_or(ExecutionError::MissingId)?;
    let call = CallContext {
        id: id.as_str().ok_or(ExecutionError::MissingId)?,
        include_in_body: chat.include_call_id,
        started,
        errors: &chat.errors,
    };
    let model = data.get("model").and_then(JsonValue::as_str);
    let mut deployment = match routed_deployment(chat, model, caller).await {
        Ok(deployment) => deployment,
        Err(error) => {
            let body = BTreeMap::from([("detail", error.detail)]);
            return Ok((ProxyModelNotFoundError::STATUS, Json(body)).into_response());
        }
    };
    apply_transport(&mut deployment, &mut data)?;
    let prepared = prepare(caller, original, &data)?;
    Ok(Box::pin(execute_chat(chat, prepared, &deployment, &call)).await)
}

// The production step returns the resolved edge settings in data, without the intermediate intake result.
fn apply_transport(
    deployment: &mut ChatDeployment,
    data: &mut Object,
) -> Result<(), ExecutionError> {
    // The chat deployment has one deadline and no per-call retry budget.
    for name in ["stream_timeout", "num_retries", "base_url", "api_base"] {
        if data.get(name).is_some_and(|value| !value.is_null()) {
            return Err(ExecutionError::Parameter { name });
        }
    }
    if let Some(key) = take_text(data, "api_key")? {
        deployment.api_key = Some(SecretString::from(key));
        deployment.authorization = None;
    }
    if let Some(organization) = take_text(data, "organization")? {
        deployment.organization = Some(organization);
    }
    if let Some(value) = data.remove("timeout").filter(|item| !item.is_null()) {
        let invalid = ExecutionError::Parameter { name: "timeout" };
        let Some(seconds) = value.as_f64() else {
            return Err(invalid);
        };
        let timeout = Duration::try_from_secs_f64(seconds).map_err(|_error| invalid)?;
        deployment.timeout = timeout;
        deployment.timeout_seconds = seconds;
    }
    Ok(())
}

fn take_text(data: &mut Object, name: &'static str) -> Result<Option<String>, ExecutionError> {
    match data.remove(name) {
        Some(JsonValue::String(text)) => Ok(Some(text)),
        None | Some(JsonValue::Null) => Ok(None),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Object(_) | JsonValue::Array(_),
        ) => Err(ExecutionError::Parameter { name }),
    }
}

fn chat_state(state: &ServerState) -> Result<ChatRouteState, ExecutionError> {
    let executor = Arc::clone(&state.executor);
    let calls = ChatCalls::new(&state.config, Arc::clone(&executor), state)
        .map_err(|source| ExecutionError::Calls(Box::new(source)))?;
    let counter = Arc::clone(&calls.counter);
    Ok(ChatRouteState {
        executor,
        counter,
        calls: Arc::new(calls),
        include_call_id: state
            .config
            .sections
            .error_body_call_id
            .include_call_id_in_error_body,
        errors: Arc::new(ErrorLayer::new()?),
        step: Arc::new(OnceCell::new()),
        cache: Arc::new(OnceCell::new()),
        failure: Arc::new(OnceCell::new()),
    })
}

fn prepare(
    caller: &IntakeCaller,
    original: &PromptParams,
    data: &Object,
) -> Result<PreparedChat, ExecutionError> {
    let bytes = serde_json::to_vec(data)?;
    let mut request = provider_request(original, data)?;
    let client_model = Some(request_model(original).to_owned());
    let stream = stream_caller(caller, &bytes, client_model, &mut request);
    Ok(PreparedChat {
        request,
        has_content: first_message_has_content(&bytes),
        stream,
        stepped: None,
    })
}

mod options;
mod tests;
