use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_router::cooldown_decisions::failure::FailureClass;
use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::latency_observations::event::{
    Channel, FailureEvent, RequestChannels, SuccessEvent, TokenUsage,
};
use betterlite_router::router_observations::logged::model_info_id;

use super::{CHAT_CALL_TYPES, LATENCY_NAME, model_group};

// the class name of the exception async_log_failure_event penalizes, litellm.Timeout
const TIMEOUT_CLASS: &str = "Timeout";

// LowestLatencyLoggingHandler: every success appends its latency, and a timeout appends the penalty
pub struct LatencyLogger {
    pub observations: Arc<LatencyObservations>,
}

impl LatencyLogger {
    // log_success_event and async_log_success_event share the one update, and an error is logged and swallowed
    fn record(&self, event: &LoggerEvent) {
        if let Err(error) = self.observations.record_success(&success(event)) {
            tracing::warn!(%error, "the latency sample update was dropped");
        }
    }
}

// the logged times and, for a chat reply, the usage the latency is normalized by
fn success(event: &LoggerEvent) -> SuccessEvent<'_> {
    let payload = &event.payload;
    let chat = CHAT_CALL_TYPES.contains(&payload.call_type.as_str());
    SuccessEvent {
        call_type: Some(payload.call_type.as_str()),
        channels: channels(event),
        deployment_id: model_info_id(&event.litellm_metadata).or(payload.model_id.as_deref()),
        stream: event.stream,
        start_time: payload.start_time,
        end_time: payload.end_time,
        completion_start_time: Some(payload.completion_start_time),
        usage: chat.then_some(TokenUsage {
            completion_tokens: payload.completion_tokens,
            total_tokens: payload.total_tokens,
        }),
    }
}

// the event carries litellm_params.metadata, the channel a routed chat call stamps its group in
fn channels(event: &LoggerEvent) -> RequestChannels<'_> {
    RequestChannels {
        litellm_metadata: Channel::Absent,
        metadata: Channel::Present(model_group(event)),
    }
}

#[async_trait]
impl CallbackLogger for LatencyLogger {
    fn callback_name(&self) -> &str {
        LATENCY_NAME
    }

    fn log_success_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        self.record(event);
        Ok(())
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.record(&event);
        Ok(())
    }

    // the handler has no synchronous failure hook, so only the async one penalizes a timeout
    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let payload = &event.payload;
        let class = payload
            .error_information
            .as_ref()
            .and_then(|information| information.error_class.as_ref())
            .and_then(Option::as_deref);
        let failure = if class == Some(TIMEOUT_CLASS) {
            FailureClass::Timeout
        } else {
            FailureClass::Unclassified
        };
        let timed_out = FailureEvent {
            call_type: Some(payload.call_type.as_str()),
            channels: channels(&event),
            deployment_id: model_info_id(&event.litellm_metadata).or(payload.model_id.as_deref()),
            failure,
        };
        if let Err(error) = self.observations.record_failure(&timed_out) {
            tracing::warn!(%error, "the latency penalty was dropped");
        }
        Ok(())
    }
}
