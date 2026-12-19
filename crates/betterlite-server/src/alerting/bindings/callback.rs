use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::latency_alerts::callback::slow_response_callback;
use betterlite_logging::latency_alerts::helper::{MessagePrivacy, SlowResponseRequest};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rust_decimal::prelude::ToPrimitive as _;

use crate::app::callbacks::alerting::events::{FailedCall, SlackAlertingEvents, SuccessfulCall};
use crate::state::ServerState;

// health introspection names a callback by its class or bound method, so neither may read "slack"
pub const METRICS_CALLBACK_NAME: &str = "SlackAlerting";
pub const LATENCY_CALLBACK_NAME: &str = "response_taking_too_long_callback";

// the call types whose response is a ModelResponse, the only response whose completion tokens LiteLLM reads
const MODEL_RESPONSE_CALL_TYPES: [&str; 2] = ["completion", "acompletion"];

// isinstance(exception, openai.APIError): ProxyException, BudgetExceededError and the guardrail errors are plain Exceptions
const PROVIDER_ERROR_CLASSES: [&str; 24] = [
    "AuthenticationError",
    "NotFoundError",
    "BadRequestError",
    "ImageFetchError",
    "VectorStoreSearchError",
    "UnprocessableEntityError",
    "Timeout",
    "PermissionDeniedError",
    "RateLimitError",
    "ContextWindowExceededError",
    "RejectedRequestError",
    "ContentPolicyViolationError",
    "ServiceUnavailableError",
    "BadGatewayError",
    "InternalServerError",
    "APIError",
    "APIConnectionError",
    "APIResponseValidationError",
    "JSONSchemaValidationError",
    "UnsupportedParamsError",
    "InvalidRequestError",
    "MockException",
    "LiteLLMUnknownProvider",
    "MidStreamFallbackError",
];

// SlackAlerting registered as a logger; the state is weak since the logger lives inside its ProxyLogging
pub struct AlertMetricsLogger {
    pub state: Weak<ServerState>,
}

// the bound response_taking_too_long_callback, registered on its own as a success callback
pub struct AlertLatencyLogger {
    pub state: Weak<ServerState>,
}

fn slack_alerting_events(state: &ServerState) -> SlackAlertingEvents {
    SlackAlertingEvents {
        logging: Arc::clone(&state.shared.proxy_logging),
        routers: Arc::clone(&state.shared.router_views),
        catalog: Arc::clone(&state.shared.bundled_catalog),
    }
}

fn model_response_tokens(payload: &StandardLoggingPayload) -> Option<i64> {
    MODEL_RESPONSE_CALL_TYPES
        .contains(&payload.call_type.as_str())
        .then_some(payload.completion_tokens)
}

// the failed call as kwargs["exception"]: a provider APIError keeps its status, every other failure counts as no outage
fn provider_error(payload: &StandardLoggingPayload) -> Option<ErrorClass> {
    let information = payload.error_information.as_ref()?;
    let class = information.error_class.as_ref()?.as_deref()?;
    if !PROVIDER_ERROR_CLASSES.contains(&class) {
        return None;
    }
    let code = information.error_code.as_ref()?.as_deref()?;
    let status = code.parse::<u16>().ok()?;
    let context = ErrorContext {
        message: payload.error_str.clone().unwrap_or_default(),
        model: Some(payload.model.clone()),
        provider: payload.custom_llm_provider.clone(),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    };
    Some(ErrorClass::Api(Box::new(ApiDetails { context, status })))
}

// kwargs["litellm_params"] as the latency helper reads it: the request metadata and the deployment's api_base
fn latency_params(event: &LoggerEvent) -> IndexMap<String, Json> {
    let metadata = Json::Object(event.litellm_metadata.as_ref().clone());
    let mut params = IndexMap::from([("metadata".to_owned(), metadata)]);
    if !event.payload.api_base.is_empty() {
        let api_base = Json::Text(event.payload.api_base.clone());
        params.insert("api_base".to_owned(), api_base);
    }
    params
}

// SlackAlerting.async_log_success_event's inputs; a time past f64's range skips the event
fn successful_call(payload: &StandardLoggingPayload) -> Option<SuccessfulCall<'_>> {
    Some(SuccessfulCall {
        model_id: payload.model_id.as_deref().unwrap_or_default(),
        start_time: payload.start_time.to_f64()?,
        end_time: payload.end_time.to_f64()?,
        completion_tokens: model_response_tokens(payload),
    })
}

async fn record_success(events: &SlackAlertingEvents, payload: &StandardLoggingPayload) {
    if let Some(call) = successful_call(payload) {
        events.async_log_success_event(&call).await;
    }
}

async fn record_failure(events: &SlackAlertingEvents, payload: &StandardLoggingPayload) {
    let exception = provider_error(payload);
    let call = FailedCall {
        model_id: payload.model_id.as_deref().unwrap_or_default(),
        exception: exception.as_ref(),
    };
    events.async_log_failure_event(&call).await;
}

// response_taking_too_long_callback over the payload's request, with the current privacy setting and threshold
async fn alert_slow_response(state: &ServerState, event: &LoggerEvent) {
    let params = latency_params(event);
    let payload = &event.payload;
    let privacy = MessagePrivacy {
        turn_off_message_logging: state
            .config
            .sections
            .logging_privacy
            .turn_off_message_logging,
        // litellm.redact_messages_in_exceptions has no setting here, so it keeps LiteLLM's False
        redact_messages_in_exceptions: false,
    };
    let (Some(start_time), Some(end_time)) =
        (payload.start_time.to_f64(), payload.end_time.to_f64())
    else {
        return;
    };
    let request = SlowResponseRequest {
        model: &payload.model,
        litellm_params: Some(&params),
        messages: payload.messages.as_ref(),
        input: None,
        start_time,
        end_time,
        privacy,
    };
    let check = state
        .shared
        .proxy_logging
        .slack_alerting()
        .snapshot()
        .hanging_check;
    if let Err(error) = slow_response_callback(&check, &request).await {
        tracing::error!("[Non-Blocking Error] the slow response alert failed: {error}");
    }
}

#[async_trait]
impl CallbackLogger for AlertMetricsLogger {
    fn callback_name(&self) -> &str {
        METRICS_CALLBACK_NAME
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        if let Some(state) = self.state.upgrade() {
            record_success(&slack_alerting_events(&state), &event.payload).await;
        }
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        if let Some(state) = self.state.upgrade() {
            record_failure(&slack_alerting_events(&state), &event.payload).await;
        }
        Ok(())
    }
}

#[async_trait]
impl CallbackLogger for AlertLatencyLogger {
    fn callback_name(&self) -> &str {
        LATENCY_CALLBACK_NAME
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        if let Some(state) = self.state.upgrade() {
            alert_slow_response(&state, &event).await;
        }
        Ok(())
    }
}
