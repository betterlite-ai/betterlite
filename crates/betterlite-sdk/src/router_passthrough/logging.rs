use std::sync::Arc;
use std::time::Instant;

use betterlite_core::api::passthrough_call::success::PassthroughLog;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, Messages, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::Utc;
use indexmap::IndexMap;
use uuid::Uuid;

use super::ALLM_PASSTHROUGH_ROUTE;
use super::args::{argument_error, optional_text_at, text_at};
use super::keys::{FUNCTION_ID, LITELLM_CALL_ID, LITELLM_TRACE_ID, METADATA, STREAM};
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::router_call_contract::error::GenericError;
use crate::router_generic::{METADATA_KEY, MODEL};

const DEFAULT_MESSAGE: &str = "default-message-value";

// The logging object the @client wrapper builds for a call whose kwargs carry none, with the hop's own state
pub(super) fn hop_log(
    map: &mut RequestMap,
    success: Option<Arc<OwnedSuccessHandler>>,
) -> Result<PassthroughLog, GenericError> {
    let call_id = optional_text_at(map.get(LITELLM_CALL_ID), LITELLM_CALL_ID)?
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    // the wrapper writes the call id into the kwargs the original function is called with
    map.insert(String::from(LITELLM_CALL_ID), Json::Text(call_id.clone()));
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(|error| {
        GenericError::from(plain_error(&format!(
            "the secret redactor could not be built: {error}"
        )))
    })?;
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let origin = Instant::now();
    let state = LoggingState::new(
        hop_init(map, call_id)?,
        setup,
        &redactor,
        || Uuid::new_v4().to_string(),
        move || origin.elapsed(),
    )
    .map_err(logging_error)?;
    Ok(PassthroughLog {
        state,
        correlation,
        success,
    })
}

// function_setup's kwargs once the call id is in them, before it builds the logging object
fn hop_init(map: &RequestMap, call_id: String) -> Result<LoggingInit, GenericError> {
    let kwargs = map.clone();
    Ok(LoggingInit {
        model: text_at(map.get(MODEL), MODEL)?,
        call_type: String::from(ALLM_PASSTHROUGH_ROUTE),
        start_time: Utc::now().fixed_offset(),
        litellm_call_id: call_id,
        function_id: optional_text_at(map.get(FUNCTION_ID), FUNCTION_ID)?.unwrap_or_default(),
        messages: Some(Messages::Text(String::from(DEFAULT_MESSAGE))),
        stream: Some(matches!(map.get(STREAM), Some(Json::Bool(true)))),
        litellm_trace_id: optional_text_at(map.get(LITELLM_TRACE_ID), LITELLM_TRACE_ID)?,
        kwargs,
        litellm_params: logging_params(map)?,
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    })
}

// function_setup's litellm_params: the api_base default, metadata, and litellm_metadata under both names
fn logging_params(map: &RequestMap) -> Result<IndexMap<String, Json>, GenericError> {
    let mut params = IndexMap::from([(String::from("api_base"), Json::Text(String::new()))]);
    if let Some(metadata) = map.get(METADATA)
        && !matches!(metadata, Json::Null)
    {
        params.insert(String::from(METADATA), metadata.clone());
    }
    if let Some(value) = map.get(METADATA_KEY) {
        let Json::Object(_) = value else {
            return Err(argument_error(METADATA_KEY, "an object"));
        };
        params.insert(String::from(METADATA_KEY), value.clone());
        if matches!(params.get(METADATA), None | Some(Json::Null)) {
            params.insert(String::from(METADATA), value.clone());
        }
    }
    Ok(params)
}

// B247's constructor rejects a litellm_session_id that is not a string, and the field name is the argument
fn logging_error(error: LoggingStateError) -> GenericError {
    match error {
        LoggingStateError::FieldType { field } => argument_error(field, "a string"),
    }
}
