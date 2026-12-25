use std::mem;
use std::sync::Arc;

use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::callback_failure::handle_callback_failure;
use super::delivery::DeliveryPlan;
use super::handler::SuccessHandler;
use super::prepare::Prepared;
use super::types::{SuccessMode, SuccessResult};
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::hook_call::LoggingHookCall;
use crate::dynamic_callbacks::DynamicCallback;
use crate::logging_state::LoggingState;
use crate::spend_bodies::redaction::{redact_request_fields, redact_response, text_object};

// LiteLLM's ## LOGGING HOOK ## loop in async_success_handler; a failing hook is logged and counted, and the loop goes on
pub(super) async fn run_async_logging_hooks(
    handler: &SuccessHandler<'_>,
    state: &mut LoggingState,
    plan: &mut DeliveryPlan,
) {
    if plan.redaction.message_logging_redacted() {
        redact_logged_call(&mut state.model_call_details, &mut plan.prepared.result);
    }
    for logger in plan.callbacks.iter().filter_map(hook_logger) {
        let admission = admitted(
            logger.as_ref(),
            state,
            &mut plan.prepared,
            SuccessMode::Async,
        );
        let outcome = match admission {
            Ok(Some(call)) => logger.async_logging_hook(call).await,
            Ok(None) => continue,
            Err(error) => Err(error),
        };
        if let Err(error) = outcome {
            tracing::error!(
                callback = logger.callback_name(),
                %error,
                "LiteLLM.LoggingError: [Non-Blocking] Exception occurred in async_logging_hook"
            );
            handle_callback_failure(handler, logger.callback_name(), &error);
        }
    }
}

// success_handler's sync loop has no guard of its own, so the first error ends the sync success handler
pub(super) fn run_sync_logging_hooks(
    state: &mut LoggingState,
    plan: &mut DeliveryPlan,
) -> Result<(), LoggerError> {
    if plan.redaction.message_logging_redacted() {
        redact_logged_call(&mut state.model_call_details, &mut plan.prepared.result);
    }
    for logger in plan.callbacks.iter().filter_map(hook_logger) {
        if let Some(call) = admitted(
            logger.as_ref(),
            state,
            &mut plan.prepared,
            SuccessMode::Sync,
        )? {
            logger.logging_hook(call)?;
        }
    }
    Ok(())
}

// the loop walks only CustomLogger callbacks; a name no native logger answers has no hook
fn hook_logger(callback: &DynamicCallback) -> Option<&Arc<dyn CallbackLogger>> {
    match callback {
        DynamicCallback::Logger(logger) => Some(logger),
        DynamicCallback::Name(_) => None,
    }
}

const fn logged_result(result: &mut SuccessResult) -> &mut Json {
    match result {
        SuccessResult::Chat(response)
        | SuccessResult::Embeddings(response)
        | SuccessResult::Chunk(response)
        | SuccessResult::Typed(response)
        | SuccessResult::Other(response) => response,
    }
}

// A guardrail runs only when its logging_only gate answers true and then drops the shadow snapshot; an async CustomLogger with message_logging off redacts first
fn admitted<'call>(
    logger: &dyn CallbackLogger,
    state: &'call mut LoggingState,
    prepared: &'call mut Prepared,
    mode: SuccessMode,
) -> Result<Option<LoggingHookCall<'call>>, LoggerError> {
    let guardrail = logger.is_custom_guardrail();
    if guardrail {
        if !logger.runs_logging_hook(&state.model_call_details)? {
            return Ok(None);
        }
        prepared.guardrail_snapshot = None;
    }
    if !guardrail && mode == SuccessMode::Async && !logger.message_logging() {
        redact_logged_call(&mut state.model_call_details, &mut prepared.result);
    }
    Ok(Some(LoggingHookCall {
        kwargs: &mut state.model_call_details,
        result: logged_result(&mut prepared.result),
        call_type: &state.call_type,
    }))
}

// perform_redaction: the request fields in place, and the result by its type, so every later callback receives the redacted one
fn redact_logged_call(details: &mut IndexMap<String, Json>, result: &mut SuccessResult) {
    redact_request_fields(details);
    match result {
        SuccessResult::Chat(response)
        | SuccessResult::Typed(response)
        | SuccessResult::Other(response) => {
            if *response != Json::Null {
                *response = redact_response(mem::replace(response, Json::Null));
            }
        }
        SuccessResult::Embeddings(response) => {
            if let Json::Object(fields) = response
                && let Some(data) = fields.get_mut("data")
                && *data != Json::Null
            {
                *data = Json::List(Vec::new());
            }
        }
        SuccessResult::Chunk(response) => {
            if *response != Json::Null {
                *response = text_object();
            }
        }
    }
}
