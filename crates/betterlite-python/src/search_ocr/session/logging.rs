use betterlite_core::search::call_log::logging_state as search_logging_state;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_logging::logging_pre_post::env::{DebugSettings, GlobalFlags, LogSink, PrePostEnv};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_sdk::call_wrapper::error::plain_error;
use chrono::Utc;

use super::SessionCore;
use crate::search_ocr::error::NativeFailure;

mod tests;

// litellm.search's logging object: the call's own ids, no messages and no callbacks to hand records on
pub(super) fn logging_state(
    core: &SessionCore,
    provider: &str,
) -> Result<LoggingState, NativeFailure> {
    search_logging_state(provider, &core.redactor)
        .map_err(|error| class_failure(plain_error(&error.to_string()), Vec::new()))
}

pub(super) fn pre_post_env<'env>(
    core: &'env SessionCore,
    sink: &'env dyn LogSink,
) -> PrePostEnv<'env> {
    PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: true,
            key_info: true,
        },
        redactor: &core.redactor,
        log: sink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: Utc::now().fixed_offset(),
    }
}

// The provider _context names: custom_llm_provider, else the model's own prefix before the first slash
pub(super) fn provider_of<'model>(
    model: &'model str,
    custom_llm_provider: Option<&'model str>,
) -> &'model str {
    custom_llm_provider
        .unwrap_or_else(|| model.split_once('/').map_or("", |(prefix, _rest)| prefix))
}

pub(super) fn class_failure(class: ErrorClass, headers: Vec<(String, String)>) -> NativeFailure {
    let message = class_message(&class);
    NativeFailure::Class {
        class,
        message,
        headers,
    }
}
