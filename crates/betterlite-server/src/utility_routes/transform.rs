use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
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
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::compatible_line_stream::Mode;
use betterlite_provider::compatible_chat_call::error::CompatibleChatError;
use betterlite_provider::compatible_chat_call::execution::CompatibleChatExecution;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use uuid::Uuid;

use super::UtilityRouteError;
use super::metadata::MetadataState;
use crate::auth::request_body_safety::{CoreMetadata, request_model};
use crate::state::ServerState;

const RAW_REQUEST_MODEL: &str = "gpt-3.5-turbo";
const RAW_REQUEST_CALL_ID: &str = "1234";
const RAW_REQUEST_FAKE_KEY: &str = "my-fake-api-key";
const RAW_REQUEST_MISSING: &str = "raw request was not captured before the provider call; check the proxy logs for the pre_call error";

#[derive(Deserialize)]
pub(super) struct TransformRequestBody {
    pub call_type: String,
    pub request_body: JsonObject,
}

// LiteLLM's transform_request: the body safety scan, then return_raw_request for the call type
pub(super) async fn transform_request(
    state: &ServerState,
    request: &TransformRequestBody,
) -> Result<Json, UtilityRouteError> {
    let body = &request.request_body;
    is_request_body_safe(&RequestBodySafety {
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
    })
    .map_err(|error| UtilityRouteError::nested(StatusCode::BAD_REQUEST, error.to_string()))?;
    match request.call_type.as_str() {
        // litellm.completion runs the pre-call log synchronously and raises before the provider call
        "completion" => capture_chat(state, body).await,
        // litellm.acompletion returns a coroutine nobody awaits, so no pre-call log ever runs
        "acompletion" => Ok(error_body(String::new())),
        other => Ok(error_body(format!(
            "call_type={other} is not implemented by betterlite's return_raw_request"
        ))),
    }
}

fn error_body(message: String) -> Json {
    Json::Object(IndexMap::from([("error".to_owned(), Json::Text(message))]))
}

fn decode_messages(messages: &Json) -> Result<Vec<ChatMessage>, String> {
    let value = serde_json::to_value(messages).map_err(|error| error.to_string())?;
    serde_json::from_value(value).map_err(|error| error.to_string())
}

async fn capture_chat(state: &ServerState, body: &JsonObject) -> Result<Json, UtilityRouteError> {
    let Some(Json::Text(model)) = body.get("model") else {
        return Ok(error_body(String::from("model is required")));
    };
    let messages_json = body.get("messages").cloned().unwrap_or(Json::Null);
    let messages = match decode_messages(&messages_json) {
        Ok(messages) => messages,
        Err(error) => return Ok(error_body(error)),
    };
    let metadata =
        MetadataState::build(&state.config, Arc::clone(&state.executor.bundled_catalog))?;
    let resolution = metadata.resolution();
    let fake_key = SecretString::from(String::from(RAW_REQUEST_FAKE_KEY));
    let api_base = match body.get("api_base") {
        Some(Json::Text(api_base)) => Some(api_base.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    };
    let request = ResolutionRequest {
        model,
        custom_llm_provider: None,
        api_base,
        api_key: Some(&fake_key),
    };
    let resolved = match resolve(&request, &resolution) {
        Ok(resolved) => resolved,
        Err(error) => return Ok(error_body(error.to_string())),
    };
    let provider = resolved.provider.slug().to_owned();
    let mut options = body.clone();
    for key in ["model", "messages", "api_base", "custom_llm_provider"] {
        options.shift_remove(key);
    }
    let mut logging = match logging_state(state, body) {
        Ok(logging) => logging,
        Err(error) => return Ok(error_body(error)),
    };
    let env = PrePostEnv {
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
    };
    let execution = CompatibleChatExecution {
        model,
        messages: &messages,
        custom_llm_provider: &provider,
        api_base,
        api_key: Some(&fake_key),
        headers: None,
        optional_params: &options,
        custom_endpoint: false,
        timeout: None,
        mode: Mode::Sync,
        fake_stream: false,
        transform_messages: None,
        streaming_decoder: None,
        identifier: Uuid::new_v4,
        clock: || chrono::Utc::now().timestamp_millis(),
    };
    match execution.plan(&mut logging, &env) {
        Ok(_plan) => {}
        Err(CompatibleChatError::PreCall(PrePostError::RawRequestCaptured)) => {}
        Err(error) => return Ok(error_body(error.to_string())),
    }
    match logging.model_call_details.get("raw_request_typed_dict") {
        Some(captured @ Json::Object(_)) => Ok(captured.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => Ok(error_body(String::from(RAW_REQUEST_MISSING))),
    }
}

// return_raw_request builds its logging object with these dummy values, so the recorded body comes
// from the execution's own pre-call arguments
fn logging_state(state: &ServerState, body: &JsonObject) -> Result<LoggingState, String> {
    let mut correlation = CorrelationContext::default();
    let init = LoggingInit {
        model: String::from(RAW_REQUEST_MODEL),
        call_type: String::from("acompletion"),
        start_time: chrono::Utc::now().fixed_offset(),
        litellm_call_id: String::from(RAW_REQUEST_CALL_ID),
        function_id: String::from(RAW_REQUEST_CALL_ID),
        messages: Some(Messages::Values(vec![Json::Object(IndexMap::from([
            ("role".to_owned(), Json::Text(String::from("user"))),
            ("content".to_owned(), Json::Text(String::from("hi"))),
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
    };
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let next_trace_id = || (state.executor.next_id)().to_string();
    LoggingState::new(init, setup, &state.executor.redactor, next_trace_id, || {
        Duration::ZERO
    })
    .map_err(|error| error.to_string())
}
