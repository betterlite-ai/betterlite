use std::cell::OnceCell;
use std::sync::{Arc, RwLock};

use betterlite_config::sections::logging_privacy::Settings;
use betterlite_models::decisions::Json;
use futures_util::FutureExt as _;

use super::assembled::{ASYNC_STREAM_RESPONSE_KEY, COMPLETE_STREAMING_RESPONSE};
use super::callback_failure::handle_callback_failure;
use super::delivery::{
    DeliveryPlan, PROXY_CALLBACK_MARKER, callback_logger, callback_payload, deliver_async,
    deliver_sync, may_run_callback, shared_success_call,
};
use super::logging_hooks::{run_async_logging_hooks, run_sync_logging_hooks};
use super::payload_state::{STANDARD_LOGGING_OBJECT, standard_logging_object};
use super::ports::{StandardPayloadBuilder, StreamAssembler, SuccessClock, SuccessCost};
use super::prepare::{Prepared, store_payload};
use super::redaction::redacted_payload;
use super::request_redaction::redact_payload;
use super::response_cost::stream::price_assembled;
use super::response_cost::{begin_async, finish_begin, prepare_if_sync_runs};
use super::types::{PASS_THROUGH_CALL_TYPE, SuccessMode, SuccessRequest};
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::{LoggerEvent, SuccessCall};
use crate::fields::payload::StandardLoggingPayload;
use crate::logging_metadata::params::metadata_from_litellm_params;
use crate::logging_state::LoggingState;
use crate::logging_state::correlation::{CorrelationContext, restore_correlation_context};
use crate::logging_state::events::{LoggingEvent, is_sync_litellm_request};
use crate::otel::proxy_runtime::slot::{enter_request_slot, enter_request_slot_sync};
use crate::registry::CallbackRegistry;

pub struct SuccessHandler<'handler> {
    pub registry: &'handler RwLock<CallbackRegistry>,
    pub payload_builder: &'handler dyn StandardPayloadBuilder,
    pub stream_assembler: &'handler dyn StreamAssembler,
    pub clock: &'handler dyn SuccessClock,
    pub excluded_fields: &'handler [String],
    pub known_callback: &'handler (dyn Fn(&str) -> bool + Send + Sync),
    pub privacy: Settings,
    pub cost: Option<Arc<dyn SuccessCost>>,
}

pub fn success_handler(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    correlation: &mut CorrelationContext,
    request: &SuccessRequest,
) {
    let slot = state.request_slot.clone();
    // LiteLLM's success_handler logs the first error of its body and ends there
    if let Err(error) = enter_request_slot_sync(slot, || run_sync_success(handler, state, request))
    {
        tracing::error!(
            %error,
            "LiteLLM.LoggingError: [Non-Blocking] Exception occurred while success logging"
        );
    }
    restore_correlation_context(state, correlation);
}

fn run_sync_success(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    request: &SuccessRequest,
) -> Result<(), LoggerError> {
    // the sync mode polls its cost port once, so finishing never waits
    if let Some(prepared) = prepare_if_sync_runs(handler, state, request)
        && let Some(Some(mut plan)) =
            finish_begin(handler, state, prepared, SuccessMode::Sync).now_or_never()
    {
        run_sync_logging_hooks(state, &mut plan)?;
        run_sync_callbacks(handler, state, &plan);
    }
    Ok(())
}

pub async fn async_success_handler(
    handler: &SuccessHandler<'_>,
    logging: &mut LoggingState,
    context: &mut CorrelationContext,
    call: &SuccessRequest,
) {
    tracing::debug!(cache_hit = ?call.cache_hit, "LiteLLM-Async Success Call");
    enter_request_slot(
        logging.request_slot.clone(),
        run_async_success(handler, logging, call, context),
    )
    .await;
}

async fn run_async_success(
    handler: &SuccessHandler<'_>,
    logging: &mut LoggingState,
    call: &SuccessRequest,
    context: &mut CorrelationContext,
) {
    if let Some(mut plan) = begin_async(handler, logging, call).await {
        run_async_logging_hooks(handler, logging, &mut plan).await;
        // boxed, since the payload would otherwise sit in this future across every delivery and pass clippy's large_futures cap
        let built: Box<OnceCell<Option<StandardLoggingPayload>>> = Box::default();
        let mut shared_call: Option<Arc<SuccessCall>> = None;
        for logger in plan.callbacks.iter().filter_map(callback_logger) {
            if !may_run_callback(logging, logger.as_ref()) {
                continue;
            }
            let details = if plan.stream_event {
                None
            } else {
                logger
                    .reads_call_details()
                    .then(|| shared_success_call(&mut shared_call, logging, &plan))
            };
            let stored = built.get_or_init(|| event_payload(handler, logging, &plan));
            let selected = stored
                .as_ref()
                .and_then(|source| logger_payload(handler, logger.as_ref(), source));
            let Some(payload) =
                callback_payload(logging, &plan.prepared, logger.as_ref(), selected)
            else {
                continue;
            };
            let event = callback_event(logging, &plan, payload);
            if let Err(failure) =
                deliver_async(logger.as_ref(), event, plan.stream_event, details).await
            {
                handle_callback_failure(handler, logger.callback_name(), &failure);
            }
        }
    }
    restore_correlation_context(logging, context);
}

pub(super) const fn stream_key(mode: SuccessMode) -> &'static str {
    match mode {
        SuccessMode::Sync => COMPLETE_STREAMING_RESPONSE,
        SuccessMode::Async => ASYNC_STREAM_RESPONSE_KEY,
    }
}

pub(super) const fn logging_event(mode: SuccessMode) -> LoggingEvent {
    match mode {
        SuccessMode::Sync => LoggingEvent::SyncSuccess,
        SuccessMode::Async => LoggingEvent::AsyncSuccess,
    }
}

fn run_sync_callbacks(handler: &SuccessHandler<'_>, state: &LoggingState, plan: &DeliveryPlan) {
    let built = OnceCell::new();
    let is_sync_request = is_sync_litellm_request(&state.litellm_params);
    for logger in plan.callbacks.iter().filter_map(callback_logger) {
        if !may_run_callback(state, logger.as_ref())
            || !is_sync_request
            || state.call_type == PASS_THROUGH_CALL_TYPE
        {
            continue;
        }
        let Some(payload) = built.get_or_init(|| event_payload(handler, state, plan)) else {
            return;
        };
        let event = callback_event(state, plan, payload.clone());
        if let Err(error) = deliver_sync(logger.as_ref(), &event, plan.stream_event) {
            handle_callback_failure(handler, logger.callback_name(), &error);
        }
    }
}

fn callback_event(
    state: &LoggingState,
    plan: &DeliveryPlan,
    payload: StandardLoggingPayload,
) -> Arc<LoggerEvent> {
    Arc::new(LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Object(state.callback_dynamic_params.clone())),
        litellm_metadata: Arc::new(metadata_from_litellm_params(&state.litellm_params)),
        stream: state.stream == Some(true),
        guardrail_snapshot: plan.prepared.guardrail_snapshot.clone(),
    })
}

// the logger's own redaction of the payload; LiteLLM's limiters read the call id from kwargs, where the excluded fields never reach
fn logger_payload(
    handler: &SuccessHandler<'_>,
    logger: &dyn CallbackLogger,
    stored: &StandardLoggingPayload,
) -> Option<StandardLoggingPayload> {
    let now = handler.clock.now();
    match redacted_payload(stored, logger, handler.excluded_fields, now) {
        Ok(mut redacted) if logger.callback_name().contains(PROXY_CALLBACK_MARKER) => {
            redacted.litellm_call_id.clone_from(&stored.litellm_call_id);
            Some(redacted)
        }
        Ok(redacted) => Some(redacted),
        Err(error) => {
            tracing::warn!(
                callback = logger.callback_name(),
                %error,
                "the standard logging payload could not be redacted"
            );
            None
        }
    }
}

pub(super) async fn complete_stream(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    prepared: &Prepared,
    mode: SuccessMode,
) -> Option<Json> {
    let assembled = handler
        .stream_assembler
        .assemble(state, &prepared.result, mode);
    let Some(complete) = assembled else {
        return pass_through_response(handler, state, prepared, mode);
    };
    state
        .model_call_details
        .insert(stream_key(mode).to_owned(), complete.clone());
    price_assembled(handler, state, &complete, mode).await;
    store_built_payload(handler, state, prepared, &complete);
    Some(complete)
}

// the async body logs a pass-through result as the complete response; its cost stays unset unless a handler set one
fn pass_through_response(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    prepared: &Prepared,
    mode: SuccessMode,
) -> Option<Json> {
    if mode != SuccessMode::Async || state.call_type != PASS_THROUGH_CALL_TYPE {
        return None;
    }
    let response = prepared.result.response().clone();
    state
        .model_call_details
        .insert(ASYNC_STREAM_RESPONSE_KEY.to_owned(), response.clone());
    state
        .model_call_details
        .entry("response_cost".to_owned())
        .or_insert(Json::Null);
    if !state
        .model_call_details
        .contains_key(STANDARD_LOGGING_OBJECT)
    {
        store_built_payload(handler, state, prepared, &response);
    }
    Some(response)
}

fn store_built_payload(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    prepared: &Prepared,
    response: &Json,
) {
    let payload =
        handler
            .payload_builder
            .build(state, response, prepared.start_time, prepared.end_time);
    store_payload(state, payload.as_ref());
}

// The event's payload is the standard logging object; a chunk without one asks B190 for a fresh build
fn event_payload(
    handler: &SuccessHandler<'_>,
    state: &LoggingState,
    plan: &DeliveryPlan,
) -> Option<StandardLoggingPayload> {
    let stored = standard_logging_object(state)
        .map_err(|error| tracing::warn!(%error, "the standard logging payload could not be read"))
        .ok()?;
    if stored.is_some() {
        return stored;
    }
    let mut built = handler.payload_builder.build(
        state,
        plan.prepared.result.response(),
        plan.prepared.start_time,
        plan.prepared.end_time,
    )?;
    if plan.redaction.stored_payload_is_redacted() {
        redact_payload(&mut built);
    }
    Some(built)
}
