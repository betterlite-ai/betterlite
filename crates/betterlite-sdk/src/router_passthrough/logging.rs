use std::sync::Arc;

use betterlite_core::api::passthrough_call::success::PassthroughLog;
use betterlite_logging::dynamic_callbacks::error::DynamicCallbackError;
use betterlite_logging::dynamic_callbacks::params::standard_callback_params as callback_params;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_logging::logging_privacy::callbacks::TrustedCallbacks;
use betterlite_logging::logging_privacy::request::PrivacyRequest;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, Messages, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_models::decisions::Json;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use secrecy::SecretString;
use thiserror::Error;

use super::ALLM_PASSTHROUGH_ROUTE;
use super::PassthroughRuntime;
use super::args::{argument_error, optional_text_at, text_at};
use super::keys::{
    FUNCTION_ID, LITELLM_CALL_ID, LITELLM_PARAMS, LITELLM_TRACE_ID, METADATA, STREAM,
    TRUSTED_CALLBACK_VARS,
};
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::call_wrapper::ports::{IdSource, WrapperClock};
use crate::router_call_contract::error::{FailureCause, GenericError};
use crate::router_generic::{METADATA_KEY, MODEL};

const DEFAULT_MESSAGE: &str = "default-message-value";

#[derive(Debug, Error)]
pub enum HopError {
    #[error(transparent)]
    Argument(#[from] GenericError),
    #[error("{0}")]
    Callback(#[from] DynamicCallbackError),
    #[error("the hop's privacy view could not be built: {source}")]
    Json {
        #[from]
        source: serde_json::Error,
    },
    #[error("the secret redactor could not be built: {source}")]
    Redactor {
        #[from]
        source: RedactionError,
    },
}

impl From<HopError> for GenericError {
    fn from(hop: HopError) -> Self {
        match hop {
            HopError::Argument(error) => error,
            HopError::Callback(callback) => {
                let class = plain_error(&callback.to_string());
                let error = Arc::new(HopError::Callback(callback));
                Self::from(FailureCause::Hop { class, error })
            }
            HopError::Json { source } => {
                let class = plain_error(&source.to_string());
                let error = Arc::new(HopError::Json { source });
                Self::from(FailureCause::Hop { class, error })
            }
            HopError::Redactor { source } => {
                let class = plain_error(&source.to_string());
                let error = Arc::new(HopError::Redactor { source });
                Self::from(FailureCause::Hop { class, error })
            }
        }
    }
}

pub(super) fn hop_log(
    map: &mut RequestMap,
    success: Option<Arc<OwnedSuccessHandler>>,
    runtime: &PassthroughRuntime,
) -> Result<PassthroughLog, HopError> {
    let call_id = optional_text_at(map.get(LITELLM_CALL_ID), LITELLM_CALL_ID)?
        .unwrap_or_else(|| IdSource::next_call_id(runtime.ids.as_ref()));
    // LiteLLM's wrapper writes the id into the kwargs its function is called with, so the SDK call sees it
    map.insert(String::from(LITELLM_CALL_ID), Json::Text(call_id.clone()));
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?;
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        // LiteLLM's async wrapper builds its Logging object with correlation logging on
        settings: CorrelationSettings {
            supports_correlation_logging: true,
            request_correlation_in_logs: runtime.correlation.request_correlation_in_logs,
            secret_redaction: runtime.correlation.secret_redaction,
        },
    };
    let ids = Arc::clone(&runtime.ids);
    let clock = Arc::clone(&runtime.clock);
    let state = LoggingState::new(
        hop_init(map, call_id, runtime)?,
        setup,
        &redactor,
        move || IdSource::next_call_id(ids.as_ref()),
        move || WrapperClock::monotonic(clock.as_ref()),
    )
    .map_err(|error| logging_error(&error))?;
    Ok(PassthroughLog {
        state,
        correlation,
        success,
    })
}

fn hop_init(
    map: &RequestMap,
    call_id: String,
    runtime: &PassthroughRuntime,
) -> Result<LoggingInit, HopError> {
    let litellm_params = logging_params(map)?;
    let trusted = TrustedCallbacks {
        values: trusted_callback_vars(map)?,
    };
    let privacy = privacy_request(map)?;
    let callback_dynamic_params = callback_params(&privacy, &trusted, PrivacyContext::default())?;
    let kwargs = map.clone();
    Ok(LoggingInit {
        model: text_at(map.get(MODEL), MODEL)?,
        call_type: String::from(ALLM_PASSTHROUGH_ROUTE),
        start_time: WrapperClock::now(runtime.clock.as_ref()),
        litellm_call_id: call_id,
        function_id: optional_text_at(map.get(FUNCTION_ID), FUNCTION_ID)?.unwrap_or_default(),
        messages: Some(Messages::Text(String::from(DEFAULT_MESSAGE))),
        stream: Some(matches!(map.get(STREAM), Some(Json::Bool(true)))),
        litellm_trace_id: optional_text_at(map.get(LITELLM_TRACE_ID), LITELLM_TRACE_ID)?,
        kwargs,
        litellm_params,
        callback_dynamic_params,
        trusted_callback_vars: trusted.values.into_iter().collect(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    })
}

fn trusted_callback_vars(map: &RequestMap) -> Result<IndexMap<String, SecretString>, GenericError> {
    let vars = match map.get(TRUSTED_CALLBACK_VARS) {
        None | Some(Json::Null) => return Ok(IndexMap::new()),
        Some(Json::Object(entries)) => entries,
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(argument_error(
                TRUSTED_CALLBACK_VARS,
                "an object of strings",
            ));
        }
    };
    let mut trusted = IndexMap::new();
    for (name, value) in vars {
        let Json::Text(secret) = value else {
            return Err(argument_error(
                TRUSTED_CALLBACK_VARS,
                "an object of strings",
            ));
        };
        trusted.insert(name.clone(), SecretString::from(secret.clone()));
    }
    Ok(trusted)
}

fn privacy_request(map: &RequestMap) -> Result<PrivacyRequest, HopError> {
    // The SDK reads the trusted variables itself, so the privacy check must not see them as smuggled metadata
    let mut direct = map.clone();
    direct.shift_remove(TRUSTED_CALLBACK_VARS);
    project_litellm_params(&mut direct);
    let encoded = serde_json::to_vec(&direct)?;
    Ok(serde_json::from_slice(&encoded)?)
}

// LiteLLM reads litellm_params.metadata without restricting its siblings, so the privacy view keeps only that slot
fn project_litellm_params(map: &mut RequestMap) {
    let Some(Json::Object(params)) = map.shift_remove(LITELLM_PARAMS) else {
        return;
    };
    let mut kept = IndexMap::new();
    if let Some(Json::Object(metadata)) = params.get(METADATA) {
        kept.insert(String::from(METADATA), Json::Object(metadata.clone()));
    }
    map.insert(String::from(LITELLM_PARAMS), Json::Object(kept));
}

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
fn logging_error(error: &LoggingStateError) -> GenericError {
    match error {
        LoggingStateError::FieldType { field } => argument_error(field, "a string"),
    }
}
