use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::envelope::EnvelopeError;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_models::prompt_contracts::PromptParams;
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::secret::Redactor;
use thiserror::Error;
use tokio::sync::OnceCell;

use super::call_hooks::error::HookSetupError;
use super::stepped::{StepRequest, called_chat, route_parts};
use super::{ChatRouteState, ErrorLayer};
use crate::api::request_intake::IntakeCaller;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_routing::realtime::{RequestCallsError, request_calls};
use crate::app::inference::router_routing::selection::route_plan;
use crate::messages_call::MessagesCallError;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput};
use crate::server::error::ChatCallsError;
use crate::state::ServerState;

const ACOMPLETION: &str = "acompletion";

#[derive(Error)]
pub(crate) enum ExecutionError {
    #[error("chat transport is unavailable")]
    Calls(#[source] Arc<ChatCallsError>),
    #[error("chat error handling is unavailable")]
    Envelope(#[from] EnvelopeError),
    #[error("chat setup failed")]
    Setup(#[source] Arc<Self>),
    #[error("could not set up the prompt call")]
    Hooks(#[from] HookSetupError),
    #[error("the router is unavailable")]
    Router(#[from] RequestCallsError),
    #[error("prompt pre-call failed")]
    PreCall(#[source] Box<PreCallError>),
    #[error("could not encode the chat request")]
    Encode(#[from] serde_json::Error),
}

impl fmt::Debug for ExecutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

pub(crate) struct Execution {
    server: Arc<ServerState>,
    chat: Result<ChatRouteState, Arc<ExecutionError>>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
}

impl Execution {
    pub(crate) fn new(server: &Arc<ServerState>) -> Self {
        let chat = chat_state(server).map_err(Arc::new);
        Self {
            server: Arc::clone(server),
            chat,
            step: pre_call_step(server),
        }
    }

    async fn unknown_model(
        &self,
        data: &Object,
        key: &UserAPIKeyAuth,
    ) -> Result<Option<Response>, ExecutionError> {
        let calls = request_calls(&self.server).await?;
        // route_request raises ProxyModelNotFoundError before any call; every other refusal is the chat route's to answer
        let planned = route_plan(&self.server, &calls, ACOMPLETION, data, Some(key));
        if let Err(MessagesCallError::NotFound(missing)) = Box::pin(planned).await {
            let body = BTreeMap::from([("detail", missing.detail)]);
            return Ok(Some(
                (ProxyModelNotFoundError::STATUS, Json(body)).into_response(),
            ));
        }
        Ok(None)
    }

    // test_prompt's base_process_llm_request as acompletion: the chat route's steps, with its own answer for an unknown model
    pub(crate) async fn run(
        &self,
        caller: &IntakeCaller,
        parts: Parts,
        rendered: &PromptParams,
    ) -> Result<Response, ExecutionError> {
        let started = Instant::now();
        let chat = self
            .chat
            .as_ref()
            .map_err(|source| ExecutionError::Setup(Arc::clone(source)))?;
        let (hooks, failure) = route_parts(chat, &self.server, caller).await?;
        let data: Object = serde_json::from_slice(&serde_json::to_vec(rendered)?)?;
        let output = self
            .step
            .pre_call(PreCallInput {
                data: data.clone(),
                request: &parts,
                key: &hooks.key,
                route_type: RouteType::Completion,
                version: None,
                model: None,
                skip_guardrails: false,
            })
            .await
            .map_err(|error| ExecutionError::PreCall(Box::new(error)))?;
        if let Some(response) = self.unknown_model(&output.data, &hooks.key).await? {
            return Ok(response);
        }
        let request = StepRequest {
            server: Arc::clone(&self.server),
            parts,
            path_model: None,
            data,
        };
        let answer = called_chat(chat, request, (hooks, failure), output, started);
        Ok(Box::pin(answer).await)
    }
}

pub(super) fn chat_state(state: &ServerState) -> Result<ChatRouteState, ExecutionError> {
    let calls = state.chat_calls().map_err(ExecutionError::Calls)?;
    let counter = Arc::clone(&calls.counter);
    Ok(ChatRouteState {
        executor: Arc::clone(&state.executor),
        counter,
        calls,
        include_call_id: state
            .config
            .sections
            .error_body_call_id
            .include_call_id_in_error_body,
        errors: Arc::new(ErrorLayer::new(Redactor::clone(&state.redactor))?),
        step: Arc::new(OnceCell::new()),
        cache: Arc::new(OnceCell::new()),
        failure: Arc::new(OnceCell::new()),
    })
}

mod tests;
