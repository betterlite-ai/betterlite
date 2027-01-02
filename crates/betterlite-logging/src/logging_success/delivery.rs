use std::sync::Arc;

use betterlite_config::sections::logging_privacy::Settings;
use betterlite_http::proxy::UpstreamResponse;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::assembled::ASYNC_STREAM_RESPONSE_KEY;
use super::prepare::Prepared;
use super::recognized::DELETE_CALL_TYPES;
use super::request_redaction::should_redact_message_logging;
use super::types::SuccessMode;
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::{LoggerEvent, SuccessCall, UpstreamExchange, UpstreamRequest};
use crate::dynamic_callbacks::DynamicCallback;
use crate::fields::payload::StandardLoggingPayload;
use crate::fields::payload::records::{StandardLoggingHiddenParams, StandardLoggingMetadata};
use crate::fields::status::{LoggingStatus, get_status_fields};
use crate::fields::timestamps::{Moment, timestamp_seconds};
use crate::logging_state::LoggingState;
use crate::logging_state::callbacks::{CallbackKind, should_run_callback};
use crate::registry::CallbackRegistry;
use crate::registry::phases::CallbackPhase;

pub(super) struct DeliveryPlan {
    pub(super) prepared: Prepared,
    pub(super) callbacks: Vec<DynamicCallback>,
    pub(super) stream_event: bool,
    pub(super) redaction: Redaction,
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

// LoggerEvent requires a payload even when the logger consumes only SuccessCall or the limiter's admission id.
macro_rules! delete_event {
    ($state:ident, $prepared:ident, $call_id:ident; $($absent:ident),+ $(,)?) => {
        StandardLoggingPayload {
            $($absent: None,)+
            id: String::new(),
            trace_id: String::new(),
            session_id: String::new(),
            litellm_call_id: $call_id,
            call_type: $state.call_type.clone(),
            stream: $state.stream,
            response_cost: Decimal::ZERO,
            status: LoggingStatus::Success,
            status_fields: get_status_fields(LoggingStatus::Success, None),
            total_tokens: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            start_time: timestamp_seconds(&Moment::DateTime($prepared.start_time)),
            end_time: timestamp_seconds(&Moment::DateTime($prepared.end_time)),
            completion_start_time: timestamp_seconds(&Moment::DateTime($prepared.end_time)),
            response_time: Decimal::ZERO,
            model_map_information: IndexMap::new(),
            model: String::new(),
            api_base: String::new(),
            metadata: StandardLoggingMetadata::default(),
            saved_cache_cost: Decimal::ZERO,
            request_tags: Vec::new(),
            model_parameters: IndexMap::new(),
            hidden_params: StandardLoggingHiddenParams::default(),
        }
    };
}

// A logging hook can change the payload's id or invalidate the build, but the limiter claimed the request's original id.
pub(super) fn callback_payload(
    state: &LoggingState,
    prepared: &Prepared,
    logger: &dyn CallbackLogger,
    payload: Option<StandardLoggingPayload>,
) -> Option<StandardLoggingPayload> {
    if !DELETE_CALL_TYPES.contains(&state.call_type.as_str()) || state.stream == Some(true) {
        return payload;
    }
    let limiter = matches!(
        logger.callback_name(),
        "_PROXY_MaxParallelRequestsHandler_v3" | "_PROXY_DynamicRateLimitHandlerV3"
    );
    if let Some(mut built) = payload {
        if limiter {
            built.litellm_call_id = Some(state.litellm_call_id.clone());
        }
        return Some(built);
    }
    if !limiter && !logger.reads_call_details() {
        return None;
    }
    let call_id = limiter.then(|| state.litellm_call_id.clone());
    Some(delete_event!(state, prepared, call_id;
        classifier_input, originating_request_masked, cost_breakdown, autorouter_savings,
        autorouter_savings_estimate, baseline_observation, cost_failure_info, zero_cost_diagnostic,
        custom_llm_provider, model_id, model_group, cache_hit, cache_key, request_model_access_groups,
        end_user, requester_ip_address, user_agent, messages, response, error_str, error_information,
        guardrail_information, standard_built_in_tools_params,
    ))
}
