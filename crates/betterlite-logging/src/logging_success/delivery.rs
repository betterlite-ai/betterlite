use std::sync::{Arc, OnceLock};

use betterlite_config::sections::logging_privacy::Settings;
use betterlite_http::proxy::UpstreamResponse;

use super::assembled::ASYNC_STREAM_RESPONSE_KEY;
use super::prepare::Prepared;
use super::request_redaction::should_redact_message_logging;
use super::types::SuccessMode;
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::{LoggerEvent, SuccessCall, UpstreamExchange, UpstreamRequest};
use crate::dynamic_callbacks::DynamicCallback;
use crate::fields::payload::StandardLoggingPayload;
use crate::logging_state::LoggingState;
use crate::logging_state::callbacks::{CallbackKind, should_run_callback};
use crate::registry::CallbackRegistry;
use crate::registry::phases::CallbackPhase;

pub(super) struct DeliveryPlan {
    pub(super) prepared: Prepared,
    pub(super) callbacks: Vec<DynamicCallback>,
    pub(super) stream_event: bool,
    pub(super) redaction: Redaction,
    // the payload a dispatch without a stored one builds once for every logger it reaches
    pub(super) built: OnceLock<Option<StandardLoggingPayload>>,
}

// The one redaction decision: logger opt-outs redact the stored payload, a redacted request redacts both
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Redaction {
    None,
    LoggersOptedOut,
    MessageLogging,
}

impl Redaction {
    #[must_use]
    pub(super) const fn stored_payload_is_redacted(self) -> bool {
        match self {
            Self::None => false,
            Self::LoggersOptedOut | Self::MessageLogging => true,
        }
    }

    #[must_use]
    pub(super) const fn message_logging_redacted(self) -> bool {
        match self {
            Self::None | Self::LoggersOptedOut => false,
            Self::MessageLogging => true,
        }
    }
}

pub(super) fn global_loggers(registry: &CallbackRegistry) -> Vec<DynamicCallback> {
    registry
        .loggers(CallbackPhase::Success)
        .into_iter()
        .map(DynamicCallback::Logger)
        .collect()
}

pub(super) const PROXY_CALLBACK_MARKER: &str = "_PROXY_";

pub(super) fn may_run_callback(state: &LoggingState, logger: &dyn CallbackLogger) -> bool {
    let kind = if logger.callback_name().contains(PROXY_CALLBACK_MARKER) {
        CallbackKind::ProxyInternal
    } else {
        CallbackKind::External
    };
    should_run_callback(state, kind, &state.litellm_params)
}

pub(super) fn callback_logger(callback: &DynamicCallback) -> Option<&Arc<dyn CallbackLogger>> {
    match callback {
        DynamicCallback::Logger(logger) => Some(logger),
        DynamicCallback::Name(name) => {
            tracing::warn!(
                callback = %name,
                "no native logger answers to this callback name; skipping its success event"
            );
            None
        }
    }
}

pub(super) fn deliver_sync(
    logger: &dyn CallbackLogger,
    event: &LoggerEvent,
    stream_event: bool,
) -> Result<(), LoggerError> {
    if stream_event {
        return logger.log_stream_event(event);
    }
    logger.log_success_event(event)
}

pub(super) async fn deliver_async(
    logger: &dyn CallbackLogger,
    event: Arc<LoggerEvent>,
    stream_event: bool,
    call: Option<Arc<SuccessCall>>,
) -> Result<(), LoggerError> {
    if stream_event {
        return logger.async_log_stream_event(event).await;
    }
    match call {
        Some(shared) => logger.async_log_success_call(event, shared).await,
        None => logger.async_log_success_event(event).await,
    }
}

// One SuccessCall serves every logger that reads it, built on the first such logger and shared after
pub(super) fn shared_success_call(
    shared: &mut Option<Arc<SuccessCall>>,
    state: &LoggingState,
    plan: &DeliveryPlan,
) -> Arc<SuccessCall> {
    if let Some(call) = shared {
        return Arc::clone(call);
    }
    let call = Arc::new(success_call(state, plan));
    *shared = Some(Arc::clone(&call));
    call
}

fn success_call(state: &LoggingState, plan: &DeliveryPlan) -> SuccessCall {
    let response = state
        .model_call_details
        .get(ASYNC_STREAM_RESPONSE_KEY)
        .map_or_else(|| plan.prepared.result.response().clone(), Clone::clone);
    let upstream = upstream_exchange(
        state.upstream_request.as_ref(),
        state.httpx_response.as_ref(),
    );
    SuccessCall {
        call_details: state.model_call_details.clone(),
        response,
        message_logging_redacted: plan.redaction.message_logging_redacted(),
        upstream,
    }
}

// the observer reads both halves of the exchange, so an unpaired request or status stays absent
pub(crate) fn upstream_exchange(
    request: Option<&UpstreamRequest>,
    response: Option<&UpstreamResponse>,
) -> Option<Arc<UpstreamExchange>> {
    let (upstream_request, upstream_response) = request.zip(response)?;
    Some(Arc::new(UpstreamExchange {
        request: upstream_request.clone(),
        status_code: upstream_response.status,
    }))
}

// the async hook loop redacts the shared payload for every logger once one has message_logging off
pub(super) fn plan_redaction(
    state: &LoggingState,
    privacy: Settings,
    callbacks: &[DynamicCallback],
    mode: SuccessMode,
) -> Redaction {
    let opted_out = mode == SuccessMode::Async
        && callbacks
            .iter()
            .filter_map(callback_logger)
            .any(|logger| !logger.message_logging());
    if should_redact_message_logging(state, privacy) {
        Redaction::MessageLogging
    } else if opted_out {
        Redaction::LoggersOptedOut
    } else {
        Redaction::None
    }
}
