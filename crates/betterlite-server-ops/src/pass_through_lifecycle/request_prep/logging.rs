use std::sync::{Arc, Mutex};

use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::updates::{CallUpdate, update_environment_variables};
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    StreamJobKind, StreamLoggingJob, StreamLoggingQueue,
};
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_logging::private_json::safe_json::{DEFAULT_MAX_RECURSE_DEPTH, safe_dumps};
use betterlite_logging::reservation_binding::ReservationBinder;
use betterlite_logging::worker::{Admission, Rejection};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset, Utc};
use http::header::HeaderMap;
use indexmap::IndexMap;
use thiserror::Error;
use tokio::sync::oneshot;

use super::errors::{LoggingFailure, PassThroughError};
use super::steps::to_request_data;
use betterlite_server_passthrough::pass_through_logging::provider_dispatch::input::PassThroughResponseBody;
use betterlite_server_passthrough::pass_through_logging::success_completion::completion::PassThroughSuccessCompletion;
use betterlite_server_passthrough::pass_through_logging::success_completion::exchange::UpstreamExchange;
use betterlite_server_passthrough::pass_through_logging::success_completion::state::PassThroughRequestState;
use betterlite_server_passthrough::passthrough::callbacks::TeamCallbackWiring;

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

pub(super) fn record_model_call_details(logging: &PassThroughLoggingObject, details: &Metadata) {
    logging.object.edit(&mut |state| {
        for (name, value) in details {
            state.model_call_details.insert(name.clone(), value.clone());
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
    let update = CallUpdate {
        model: Some(model.to_owned()),
        user: Some(UNKNOWN_USER.to_owned()),
        optional_params: IndexMap::new(),
        additional_params: IndexMap::new(),
    };
    update_environment(logging, &update, litellm_params, call_id)
}

// update_environment_variables with the call's own model and user, then the call id the success handlers read
pub fn update_environment(
    logging: &PassThroughLoggingObject,
    update: &CallUpdate,
    litellm_params: &RequestData,
    call_id: &str,
) -> Result<(), PassThroughError> {
    let mut failure = None;
    logging.object.edit(&mut |state| {
        if let Err(error) = update_environment_variables(state, litellm_params, update.clone()) {
            failure = Some(error);
        }
        state
            .model_call_details
            .insert("litellm_call_id".to_owned(), Json::Text(call_id.to_owned()));
    });
    failure.map_or_else(
        || Ok(()),
        |source| {
            Err(PassThroughError::Logging {
                source: LoggingFailure::State { source },
            })
        },
    )
}

pub(crate) fn log_pre_call(
    logging: &PassThroughLoggingObject,
    call: &PreCall,
    redactor: &Redactor,
) -> Result<(), PassThroughError> {
    let sink = TracingSink;
    let environment = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor,
        log: &sink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: Utc::now().fixed_offset(),
    };
    let mut failure = None;
    logging.object.edit(&mut |state| {
        if let Err(error) = pre_call(state, call, &environment) {
            failure = Some(error);
        }
    });
    failure.map_or_else(
        || Ok(()),
        |source| {
            Err(PassThroughError::Logging {
                source: LoggingFailure::PreCall { source },
            })
        },
    )
}

pub(super) fn pre_call_input(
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

fn user_message(message: &str) -> Json {
    let mut entry = IndexMap::new();
    entry.insert(ROLE_KEY.to_owned(), Json::Text(USER_ROLE.to_owned()));
    entry.insert("content".to_owned(), Json::Text(message.to_owned()));
    Json::List(vec![Json::Object(entry)])
}

fn logged_headers(headers: &HeaderMap) -> IndexMap<String, Json> {
    let mut logged = IndexMap::new();
    for (name, value) in headers {
        // Starlette decodes header bytes as latin-1, so a value that is not UTF-8 keeps every byte as a character
        let text: String = value.as_bytes().iter().copied().map(char::from).collect();
        logged.insert(name.as_str().to_owned(), Json::Text(text));
    }
    logged
}

// pass_through_async_success_handler's arguments, owned so the queued job can outlive the reply
pub struct SuccessJob {
    pub completion: Arc<PassThroughSuccessCompletion>,
    pub logging_obj: Arc<StreamLoggingObject>,
    pub call_log: LoggingState,
    pub exchange: UpstreamExchange,
    pub response_body: Option<PassThroughResponseBody>,
    pub url_route: String,
    pub start_time: DateTime<FixedOffset>,
    pub end_time: DateTime<FixedOffset>,
    pub request_body: JsonMap,
    pub custom_llm_provider: Option<String>,
    pub state: PassThroughRequestState,
    pub kwargs: PassThroughLoggingKwargs,
}

#[derive(Debug, Error)]
pub enum SuccessQueueError {
    #[error("the logging worker refused the success job: {0:?}")]
    Rejected(Rejection),
    #[error("the queued success job stopped before reservation binding")]
    Unbound,
}

// GLOBAL_LOGGING_WORKER.ensure_initialized_and_enqueue followed by the reservation bind
pub fn submit_success(
    job: SuccessJob,
    worker: &dyn StreamLoggingQueue,
    binder: &dyn ReservationBinder,
) -> Result<(), SuccessQueueError> {
    let logging_obj = Arc::clone(&job.logging_obj);
    let (release, wait) = oneshot::channel();
    let admission = worker.submit(StreamLoggingJob {
        kind: StreamJobKind::Success,
        work: job.work(wait),
    });
    if let Admission::Rejected(reason) = admission {
        return Err(SuccessQueueError::Rejected(reason));
    }
    logging_obj.edit(&mut |state| binder.bind(&mut state.litellm_params));
    release.send(()).map_err(|()| SuccessQueueError::Unbound)
}
