use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{CallError, class_name, class_status};
use betterlite_sdk::call_wrapper::ports::CallTimes;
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

#[derive(Debug, Error)]
pub(crate) enum LegLoggingError {
    #[error("the leg's arguments do not convert to the logging request: {0}")]
    Arguments(#[source] serde_json::Error),
    #[error("{0}")]
    Setup(#[from] PreCallFailure),
}

pub(crate) struct LegLogging {
    pub(crate) success: SuccessExit,
    pub(super) failure: FailureExit,
    pub(crate) loggers: Arc<dyn LoggerResolver>,
    pub(crate) redactor: Redactor,
}

impl LegLogging {
    // wrapper_async runs function_setup for every leg, so each gets a state and a uuid4 call id of its own, never the parent's
    pub(crate) fn start(&self, arguments: &RequestMap) -> Result<LoggingHandle, LegLoggingError> {
        let mut data = serde_json::to_value(arguments)
            .and_then(serde_json::from_value::<JsonMap>)
            .map_err(LegLoggingError::Arguments)?;
        let call_id = Uuid::new_v4().to_string();
        let state = build_state(LoggingRequest {
            data: &mut data,
            route_type: RouteType::Completion,
            start_time: Utc::now().fixed_offset(),
            call_id: &call_id,
            loggers: self.loggers.as_ref(),
            redactor: &self.redactor,
        })?;
        Ok(LoggingHandle {
            state: Arc::new(Mutex::new(state)),
            correlation: Arc::new(Mutex::new(CorrelationContext::default())),
            deferred: Arc::new(Mutex::new(None)),
        })
    }

    // The SDK dispatch generates another ID unless the detached request carries the log's ID.
    pub(super) fn start_dispatch(
        &self,
        arguments: &mut RequestMap,
    ) -> Result<LoggingHandle, LegLoggingError> {
        let handle = self.start(arguments)?;
        {
            let mut state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
            let call_id = Json::Text(state.litellm_call_id.clone());
            state
                .litellm_params
                .insert("litellm_call_id".to_owned(), call_id.clone());
            arguments.insert("litellm_call_id".to_owned(), call_id);
        }
        Ok(handle)
    }

    // A detached leg has no post-call hook to release a deferred success.
    pub(super) fn served(
        &self,
        handle: &LoggingHandle,
        body: Json,
        answered_at: DateTime<FixedOffset>,
    ) -> Json {
        let reply = FullReply {
            result: SuccessResult::Chat(body.clone()),
            answered_at,
        };
        self.success.log_full_reply(&handle.state, reply);
        body
    }

    pub(super) async fn failed(&self, handle: &LoggingHandle, error: &CallError, times: CallTimes) {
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
            start_time: Some(times.start),
            end_time: Some(times.end),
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
