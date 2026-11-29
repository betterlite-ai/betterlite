use std::sync::{Arc, Mutex};

use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::updates::{CallUpdate, update_environment_variables};
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_logging::private_json::safe_json::{DEFAULT_MAX_RECURSE_DEPTH, safe_dumps};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset, Utc};
use http::header::HeaderMap;
use indexmap::IndexMap;

use super::errors::{LoggingFailure, PassThroughError};
use super::steps::to_request_data;
use crate::passthrough::callbacks::TeamCallbackWiring;

pub const PASS_THROUGH_FUNCTION_ID: &str = "1245";
const ROLE_KEY: &str = "role";
const USER_ROLE: &str = "user";
const UNKNOWN_USER: &str = "unknown";

// LiteLLM's logging object for one pass-through call, with the guardrails config it carries for later hooks.
pub struct PassThroughLoggingObject {
    pub object: Arc<StreamLoggingObject>,
    pub passthrough_guardrails_config: Mutex<Option<Json>>,
}

pub struct LoggingObjectSpec<'spec> {
    pub model: &'spec str,
    pub message: &'spec str,
    pub stream: bool,
    pub call_type: &'static str,
    pub start_time: DateTime<FixedOffset>,
    pub call_id: &'spec str,
    pub function_id: &'spec str,
    pub team_callbacks: &'spec TeamCallbackWiring,
}

pub trait LoggingObjectFactory: Send + Sync {
    fn create(
        &self,
        spec: &LoggingObjectSpec<'_>,
    ) -> Result<Arc<PassThroughLoggingObject>, PassThroughError>;
}

pub(super) fn record_model_call_details(logging: &PassThroughLoggingObject, details: Metadata) {
    logging.object.edit(&mut |state| {
        for (name, value) in details {
            state.model_call_details.insert(name, value);
        }
    });
}

pub(super) fn record_provider(
    logging: &PassThroughLoggingObject,
    provider: &str,
    litellm_params: &RequestData,
) {
    logging.object.edit(&mut |state| {
        state.model_call_details.insert(
            "custom_llm_provider".to_owned(),
            Json::Text(provider.to_owned()),
        );
        state.model_call_details.insert(
            "litellm_params".to_owned(),
            Json::Object(litellm_params.clone()),
        );
    });
}

pub(super) fn update_logging_environment(
    logging: &PassThroughLoggingObject,
    model: &str,
    litellm_params: &RequestData,
    call_id: &str,
) -> Result<(), PassThroughError> {
    let mut failure = None;
    logging.object.edit(&mut |state| {
        let update = CallUpdate {
            model: Some(model.to_owned()),
            user: Some(UNKNOWN_USER.to_owned()),
            optional_params: IndexMap::new(),
            additional_params: IndexMap::new(),
        };
        if let Err(error) = update_environment_variables(state, litellm_params, update) {
            failure = Some(error);
        }
        state
            .model_call_details
            .insert("litellm_call_id".to_owned(), Json::Text(call_id.to_owned()));
    });
    match failure {
        Some(source) => Err(PassThroughError::Logging {
            source: LoggingFailure::State { source },
        }),
        None => Ok(()),
    }
}

pub(super) fn log_pre_call(
    logging: &PassThroughLoggingObject,
    body: &JsonMap,
    logging_url: &str,
    headers: &HeaderMap,
) -> Result<(), PassThroughError> {
    let call = pre_call_input(body, logging_url, headers)?;
    let redactor =
        Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(|source| PassThroughError::Logging {
            source: LoggingFailure::Redactor { source },
        })?;
    let sink = TracingSink;
    let environment = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &redactor,
        log: &sink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: Utc::now().fixed_offset(),
    };
    run_pre_call(logging, &call, &environment)
}

fn pre_call_input(
    body: &JsonMap,
    logging_url: &str,
    headers: &HeaderMap,
) -> Result<PreCall, PassThroughError> {
    let message = safe_dumps(body, DEFAULT_MAX_RECURSE_DEPTH, None).map_err(|source| {
        PassThroughError::Logging {
            source: LoggingFailure::Dump { source },
        }
    })?;
    let complete_input_dict = to_request_data(body)?;
    Ok(PreCall {
        input: user_message(&message),
        model: None,
        additional_args: AdditionalArgs {
            api_base: Some(logging_url.to_owned()),
            headers: Some(logged_headers(headers)),
            complete_input_dict: Some(RawBody::Object(complete_input_dict)),
            request_str: None,
            openai_sdk: None,
            passthrough: IndexMap::new(),
        },
    })
}

fn run_pre_call(
    logging: &PassThroughLoggingObject,
    call: &PreCall,
    environment: &PrePostEnv<'_>,
) -> Result<(), PassThroughError> {
    let mut failure = None;
    logging.object.edit(&mut |state| {
        if let Err(error) = pre_call(state, call, environment) {
            failure = Some(error);
        }
    });
    match failure {
        Some(source) => Err(PassThroughError::Logging {
            source: LoggingFailure::PreCall { source },
        }),
        None => Ok(()),
    }
}

fn user_message(message: &str) -> Json {
    let mut entry = IndexMap::new();
    entry.insert(ROLE_KEY.to_owned(), Json::Text(USER_ROLE.to_owned()));
    entry.insert("content".to_owned(), Json::Text(message.to_owned()));
    Json::List(vec![Json::Object(entry)])
}

fn logged_headers(headers: &HeaderMap) -> IndexMap<String, Json> {
    let mut logged = IndexMap::new();
    for (name, value) in headers {
        if let Ok(text) = value.to_str() {
            logged.insert(name.as_str().to_owned(), Json::Text(text.to_owned()));
        }
    }
    logged
}
