use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;

use axum::Json as AxumJson;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::request_body_safety::{RequestBodySafety, is_request_body_safe};
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, Messages, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ResolutionError, ResolutionRequest, ResolvedModel, resolve};
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::compatible_line_stream::Mode;
use betterlite_provider::compatible_chat_call::error::CompatibleChatError;
use betterlite_provider::compatible_chat_call::execution::CompatibleChatExecution;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use uuid::Uuid;

use super::UtilityRouteError;
use super::error_response;
use super::metadata::MetadataState;
use crate::auth::request_body_safety::{CoreMetadata, request_model};
use crate::state::ServerState;

const RAW_REQUEST_MODEL: &str = "gpt-3.5-turbo";
const RAW_REQUEST_CALL_ID: &str = "1234";
const RAW_REQUEST_FAKE_KEY: &str = "my-fake-api-key";
const EMPTY_MESSAGE: &str = "";

#[derive(Deserialize)]
pub(super) struct TransformRequestBody {
    pub call_type: String,
    pub request_body: JsonObject,
}

pub(super) async fn transform_request_route(
    State(state): State<Arc<ServerState>>,
    AxumJson(body): AxumJson<TransformRequestBody>,
) -> Response {
    match transform_request(&state, &body) {
        Ok(answer) => AxumJson(answer).into_response(),
        Err(error) => error_response(error),
    }
}

#[derive(Debug, thiserror::Error)]
enum TransformError {
    #[error("model is required")]
    MissingModel,
    #[error(transparent)]
    Logging(#[from] LoggingStateError),
    #[error(transparent)]
    Messages(#[from] serde_json::Error),
    #[error(transparent)]
    Resolve(#[from] ResolutionError),
    #[error(transparent)]
    Call(#[from] CompatibleChatError),
    #[error(
        "raw request was not captured before the provider call; check the proxy logs for the pre_call error"
    )]
    RawMissing,
}

// LiteLLM's transform_request: the body safety scan, then return_raw_request for the call type
pub(super) fn transform_request(
    state: &ServerState,
    request: &TransformRequestBody,
) -> Result<Json, UtilityRouteError> {
    let body = &request.request_body;
    if let Err(error) = is_request_body_safe(&RequestBodySafety {
        body,
        model: request_model(body),
        allow_client_side_credentials: state
            .request_body_safety
            .settings
            .allow_client_side_credentials,
        allowed_hosts: &state.request_body_safety.settings.allowed_hosts,
        grants: &state.request_body_safety,
        metadata: &CoreMetadata,
        max_fallbacks: state.request_body_safety.settings.max_fallbacks,
    }) {
        return Err(UtilityRouteError::Nested {
            status: StatusCode::BAD_REQUEST,
            message: error.to_string(),
        });
    }
    match request.call_type.as_str() {
        // litellm.completion runs the pre-call log synchronously and raises before the provider call
        "completion" => capture_chat(state, body),
        // litellm.acompletion returns a coroutine nobody awaits, so no pre-call log ever runs
        "acompletion" => Ok(error_body(&EMPTY_MESSAGE)),
        other => Ok(error_body(&format!(
            "call_type={other} is not implemented by betterlite's return_raw_request"
        ))),
    }
}

fn error_body(error: &dyn Display) -> Json {
    let text = error.to_string();
    let field = (String::from("error"), Json::Text(text));
    Json::Object(IndexMap::from([field]))
}

fn capture_chat(state: &ServerState, body: &JsonObject) -> Result<Json, UtilityRouteError> {
    let metadata = MetadataState::build(
        &state.config,
        Arc::clone(&state.executor.bundled_catalog),
        state.shared.router.get().as_deref(),
    )?;
    match chat_request(state, &metadata, body) {
        Ok(captured) => Ok(captured),
        Err(error) => Ok(error_body(&error)),
    }
}

struct ChatRequest<'body> {
    model: &'body str,
    api_base: Option<&'body str>,
    custom_llm_provider: Option<&'body str>,
    messages: Vec<ChatMessage>,
    options: JsonObject,
}

impl<'body> ChatRequest<'body> {
    fn parse(body: &'body JsonObject) -> Result<Self, TransformError> {
        let Some(Json::Text(model)) = body.get("model") else {
            return Err(TransformError::MissingModel);
        };
        let raw_messages = body.get("messages").cloned().unwrap_or(Json::Null);
        let messages: Vec<ChatMessage> =
            serde_json::from_value(serde_json::to_value(raw_messages)?)?;
        let api_base = text_option(body.get("api_base"));
        let custom_llm_provider = text_option(body.get("custom_llm_provider"));
        let mut options = body.clone();
        for key in ["model", "messages", "api_base", "custom_llm_provider"] {
            options.shift_remove(key);
        }
        Ok(Self {
            model: model.as_str(),
            api_base,
            custom_llm_provider,
            messages,
            options,
        })
    }
}

const fn text_option(value: Option<&Json>) -> Option<&str> {
    match value {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

// return_raw_request resolves the provider against the cost map, then records the pre-call request
fn chat_request(
    state: &ServerState,
    metadata: &MetadataState,
    body: &JsonObject,
) -> Result<Json, TransformError> {
    let request = ChatRequest::parse(body)?;
    let resolution = metadata.resolution();
    let fake_key = SecretString::from(String::from(RAW_REQUEST_FAKE_KEY));
    let resolution_request = ResolutionRequest {
        model: request.model,
        custom_llm_provider: request.custom_llm_provider,
        api_base: request.api_base,
        api_key: Some(&fake_key),
    };
    let resolved = resolve(&resolution_request, &resolution)?;
    let mut logging = logging_state(state, body)?;
    let env = pre_post_env(state);
    let execution = chat_execution(&request, &resolved, &fake_key);
    capture_plan(&mut logging, &execution, &env)
}

// the execution return_raw_request builds around litellm.completion's arguments
fn chat_execution<'call>(
    request: &'call ChatRequest<'call>,
    resolved: &'call ResolvedModel,
    api_key: &'call SecretString,
) -> CompatibleChatExecution<'call> {
    CompatibleChatExecution {
        model: resolved.model.as_str(),
        messages: &request.messages,
        custom_llm_provider: resolved.provider.slug(),
        api_base: resolved.api_base.as_deref(),
        api_key: Some(api_key),
        headers: None,
        optional_params: &request.options,
        custom_endpoint: false,
        timeout: None,
        mode: Mode::Sync,
        fake_stream: false,
        transform_messages: None,
        streaming_decoder: None,
        identifier: Uuid::new_v4,
        clock: || chrono::Utc::now().timestamp_millis(),
    }
}

// the pre-call log raises RawRequestCaptured once the raw request is recorded, and the request is its body
fn capture_plan(
    logging: &mut LoggingState,
    execution: &CompatibleChatExecution<'_>,
    env: &PrePostEnv<'_>,
) -> Result<Json, TransformError> {
    match execution.plan(logging, env) {
        Ok(_) | Err(CompatibleChatError::PreCall(PrePostError::RawRequestCaptured)) => {}
        Err(error) => return Err(TransformError::Call(error)),
    }
    let Some(captured @ Json::Object(_)) = logging.model_call_details.get("raw_request_typed_dict")
    else {
        return Err(TransformError::RawMissing);
    };
    Ok(captured.clone())
}

fn pre_post_env(state: &ServerState) -> PrePostEnv<'_> {
    PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &state.executor.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: chrono::Utc::now().fixed_offset(),
    }
}

// return_raw_request builds its logging object with dummy values; the execution records the body
fn logging_state(
    state: &ServerState,
    body: &JsonObject,
) -> Result<LoggingState, LoggingStateError> {
    let mut correlation = CorrelationContext::default();
    let init = logging_init(body);
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let next_trace_id = || (state.executor.next_id)().to_string();
    LoggingState::new(init, setup, &state.executor.redactor, next_trace_id, || {
        Duration::ZERO
    })
}

fn logging_init(body: &JsonObject) -> LoggingInit {
    LoggingInit {
        model: String::from(RAW_REQUEST_MODEL),
        call_type: String::from("acompletion"),
        start_time: chrono::Utc::now().fixed_offset(),
        litellm_call_id: String::from(RAW_REQUEST_CALL_ID),
        function_id: String::from(RAW_REQUEST_CALL_ID),
        messages: Some(Messages::Values(vec![Json::Object(IndexMap::from([
            (String::from("role"), Json::Text(String::from("user"))),
            (String::from("content"), Json::Text(String::from("hi"))),
        ]))])),
        stream: Some(false),
        litellm_trace_id: None,
        kwargs: body.clone(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags {
            log_raw_request_response: true,
            raw_request_only: true,
        },
        callback_policy: CallbackPolicy::default(),
    }
}
