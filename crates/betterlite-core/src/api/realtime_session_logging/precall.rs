use std::sync::Arc;

use betterlite_logging::logging_pre_post::args::AdditionalArgs;
use betterlite_logging::logging_pre_post::env::{PrePostEnv, TracingSink};
use betterlite_logging::logging_pre_post::hooks::{ApiCallLogger, InputCallback};
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use chrono::Utc;

use super::PreCallSettings;
use crate::api::realtime_session_state::logging::SessionInput;

// store_input's logging_obj.pre_call: the frame itself as the input, no model, and LiteLLM's empty api_key.
pub(super) fn run(
    state: &mut LoggingState,
    input: &SessionInput<'_>,
    settings: PreCallSettings,
    redactor: &Redactor,
    loggers: &[Arc<dyn ApiCallLogger>],
) {
    let call = PreCall {
        input: logged_input(input),
        model: None,
        additional_args: AdditionalArgs::default(),
    };
    let sink = TracingSink;
    let callbacks: Vec<InputCallback<'_>> = loggers
        .iter()
        .map(|logger| InputCallback::Logger(logger.as_ref()))
        .collect();
    let environment = PrePostEnv {
        debug: settings.debug,
        globals: settings.globals,
        decision: settings.decision,
        redactor,
        log: &sink,
        input_callbacks: &callbacks,
        sentry: None,
        logger_fn: None,
        now: Utc::now().fixed_offset(),
    };
    if let Err(error) = pre_call(state, &call, &environment) {
        tracing::warn!(%error, "the realtime session's pre-call log could not be written");
    }
}

fn logged_input(input: &SessionInput<'_>) -> Json {
    match *input {
        SessionInput::Text(text) => Json::Text(text.to_owned()),
        SessionInput::Record(record) => Json::Object(record.clone()),
    }
}
