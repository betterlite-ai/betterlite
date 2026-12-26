use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::enqueue::enqueue_log_event;
use super::event::EventKind;
use super::success::async_log_success_event;
use crate::argilla_logging::logger::RandomSource;
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::{LoggerEvent, SuccessCall};
use crate::logging_success::payload_state::STANDARD_LOGGING_OBJECT;
use crate::rubrik_delivery::logger::RubrikLogger;

// rubrik/__init__.py registers the RubrikLogger itself as a callback, so it logs every success and failure event
pub struct RubrikCallback {
    pub logger: Arc<RubrikLogger>,
    pub random: Arc<dyn RandomSource>,
}

#[async_trait]
impl CallbackLogger for RubrikCallback {
    fn callback_name(&self) -> &str {
        &self.logger.settings.guardrail_name
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        _event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        async_log_success_event(&self.logger, self.random.as_ref(), &call.call_details).await;
        Ok(())
    }

    // a failure event carries only the standard logging object, whose id is the call id on a failure
    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let logged = serde_json::to_value(event.payload.as_ref())
            .and_then(serde_json::from_value::<Json>)
            .map_err(|error| LoggerError::Delivery {
                callback: self.logger.settings.guardrail_name.clone(),
                message: error.to_string(),
            })?;
        let call_details = IndexMap::from([(STANDARD_LOGGING_OBJECT.to_owned(), logged)]);
        enqueue_log_event(
            &self.logger,
            self.random.as_ref(),
            &call_details,
            EventKind::Failure,
        )
        .await;
        Ok(())
    }
}
