pub(crate) mod tests;

use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{CallError, class_name, class_status};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use chrono::{DateTime, FixedOffset, Utc};
use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;

use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::logging::{LoggingRequest, build_state};
use crate::server::ServerError;
use crate::state::ServerState;

const CALL_ID: &str = "litellm_call_id";

#[derive(Debug, Error)]
pub enum OwnCallLoggingError {
    #[error("the call's arguments do not convert to the logging request: {0}")]
    Arguments(#[source] serde_json::Error),
    #[error("{0}")]
    Setup(#[from] PreCallFailure),
    #[error("the logging wiring did not start: {0}")]
    Wiring(#[source] Box<ServerError>),
    #[error("the redaction patterns did not compile: {0}")]
    Redaction(#[source] RedactionError),
}

// function_setup and the wrapper's exits for a call no caller handed a logging object
pub(crate) struct OwnCallLogging {
    pub(crate) success: SuccessExit,
    failure: FailureExit,
    loggers: Arc<dyn LoggerResolver>,
    redactor: Redactor,
}

impl OwnCallLogging {
    pub(crate) fn for_server(server: &Arc<ServerState>) -> Result<Self, OwnCallLoggingError> {
        Ok(Self {
            success: SuccessExit::for_server(server)
                .map_err(|error| OwnCallLoggingError::Wiring(Box::new(error)))?,
            failure: FailureExit::for_server(server)
                .map_err(|error| OwnCallLoggingError::Wiring(Box::new(ServerError::from(error))))?,
            loggers: server.callback_loggers.resolver(),
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
                .map_err(OwnCallLoggingError::Redaction)?,
        })
    }

    pub(crate) fn state(
        &self,
        arguments: &RequestMap,
        route_type: RouteType,
    ) -> Result<LoggingState, OwnCallLoggingError> {
        let mut data = serde_json::to_value(arguments)
            .and_then(serde_json::from_value::<JsonMap>)
            .map_err(OwnCallLoggingError::Arguments)?;
        // wrapper_async keeps the kwargs' litellm_call_id and makes a uuid4 only when they carry none
        let call_id = match arguments.get(CALL_ID) {
            Some(Json::Text(id)) => id.clone(),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => Uuid::new_v4().to_string(),
        };
        Ok(build_state(LoggingRequest {
            data: &mut data,
            route_type,
            start_time: Utc::now().fixed_offset(),
            call_id: &call_id,
            loggers: self.loggers.as_ref(),
            redactor: &self.redactor,
        })?)
    }

    pub(crate) fn handle(state: LoggingState) -> LoggingHandle {
        LoggingHandle {
            state: Arc::new(Mutex::new(state)),
            correlation: Arc::default(),
            deferred: Arc::default(),
        }
    }

    // an acompletion: get_litellm_params records the call id among the logged litellm_params
    pub(crate) fn start(
        &self,
        arguments: &RequestMap,
    ) -> Result<LoggingHandle, OwnCallLoggingError> {
        let mut state = self.state(arguments, RouteType::Completion)?;
        let call_id = Json::Text(state.litellm_call_id.clone());
        state.litellm_params.insert(CALL_ID.to_owned(), call_id);
        Ok(Self::handle(state))
    }

    // wrapper_async writes the call id into the kwargs, so the SDK dispatch logs under the state's id instead of making its own
    pub(crate) fn start_dispatch(
        &self,
        arguments: &mut RequestMap,
    ) -> Result<LoggingHandle, OwnCallLoggingError> {
        let handle = self.start(arguments)?;
        let call_id = handle
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .litellm_call_id
            .clone();
        arguments.insert(CALL_ID.to_owned(), Json::Text(call_id));
        Ok(handle)
    }

    // only base_process_llm_request arms deferral, and no post-call hook runs for these calls to release one
    pub(crate) fn served(
        &self,
        handle: &LoggingHandle,
        result: SuccessResult,
        end: DateTime<FixedOffset>,
    ) {
        let reply = FullReply {
            result,
            answered_at: end,
        };
        self.success.log_full_reply(&handle.state, reply);
    }

    pub(crate) async fn failed(
        &self,
        handle: &LoggingHandle,
        error: &CallError,
        start: DateTime<FixedOffset>,
        end: DateTime<FixedOffset>,
    ) {
        let class = &error.class;
        let metadata = class.metadata();
        let mut facts = failure_facts(class_name(class), error.to_string(), class_status(class));
        facts.llm_provider = metadata.provider;
        facts.code = metadata.openai_code;
        facts.category = metadata.rate_limit_category.as_ref().and_then(limit_name);
        facts.rate_limit_type = metadata.rate_limit_dimension.as_ref().and_then(limit_name);
        facts.litellm_response_headers = error
            .response_headers
            .as_ref()
            .map(|headers| headers.0.clone());
        let report = FailureReport {
            exception: Arc::new(facts),
            traceback: String::new(),
            start_time: Some(start),
            end_time: Some(end),
        };
        self.failure.log_call(&handle.state, report).await;
    }
}

// The category and dimension enums already declare their wire names via serde.
fn limit_name<Label>(label: &Label) -> Option<String>
where
    Label: Serialize,
{
    transcode(label)
        .inspect_err(|error| tracing::error!(%error, "could not encode the rate limit label"))
        .ok()
}
