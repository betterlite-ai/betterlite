use std::sync::{Arc, Mutex};

use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use chrono::Utc;
use thiserror::Error;
use uuid::Uuid;

use crate::app::inference::success_logging::SuccessExit;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::logging::{LoggingRequest, build_state};

#[derive(Debug, Error)]
pub(crate) enum LegLoggingError {
    #[error("the leg's arguments do not convert to the logging request: {0}")]
    Arguments(#[source] serde_json::Error),
    #[error(transparent)]
    Setup(#[from] PreCallFailure),
}

// what a shadow or judge leg logs on: the server's success exit, the callback names it resolves and the redaction patterns
pub(crate) struct LegLogging {
    pub(crate) success: SuccessExit,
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
}
