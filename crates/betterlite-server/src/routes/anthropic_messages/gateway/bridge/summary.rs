use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_core::api::summary_execution::completion::SummaryCall;
use betterlite_core::api::summary_execution::extract::{
    CompletionAnswer, CompletionChoice, ExtractionError, extract_usage,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::chat::response::ChatUsage;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::arguments::json::{Json, Object};
use serde::Serialize;
use thiserror::Error;

use super::logging::BridgeLogging;
use crate::app::inference::success_logging::{SuccessExit, chat_reply};
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::logging::{LoggingRequest, build_state};

#[derive(Debug, Error)]
pub(in super::super) enum SummaryLogError {
    #[error(transparent)]
    Setup(#[from] PreCallFailure),
    #[error(transparent)]
    Usage(#[from] ExtractionError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(Serialize)]
struct SummaryInput<'call> {
    model: &'call str,
    messages: &'call [Json],
    litellm_metadata: &'call Object,
}

pub(in super::super) fn start(
    logging: &BridgeLogging,
    call: &SummaryCall<'_>,
) -> Result<LoggingState, SummaryLogError> {
    let input = SummaryInput {
        model: call.model,
        messages: call.messages,
        litellm_metadata: call.metadata,
    };
    let mut data = serde_json::from_value::<JsonMap>(serde_json::to_value(input)?)?;
    let request = LoggingRequest {
        data: &mut data,
        route_type: RouteType::Completion,
        start_time: logging.success.handler.clock.now(),
        call_id: &(logging.next_id)().to_string(),
        loggers: logging.loggers.as_ref(),
        redactor: &logging.redactor,
    };
    Ok(build_state(request)?)
}

#[derive(Serialize)]
struct SummaryReply<'call> {
    object: &'static str,
    model: &'call str,
    choices: Option<&'call [CompletionChoice]>,
    usage: ChatUsage,
}

// ExecutorCompletion keeps the two token counts. The limiter also reads the chat object type and total.
pub(in super::super) fn log(
    exit: &SuccessExit,
    state: LoggingState,
    answer: &CompletionAnswer,
) -> Result<(), SummaryLogError> {
    let answered_at = exit.handler.clock.now();
    let counts = extract_usage(answer)?;
    let reply = SummaryReply {
        object: "chat.completion",
        model: &state.model,
        choices: answer.choices.as_deref(),
        usage: ChatUsage {
            prompt_tokens: counts.input_tokens,
            completion_tokens: counts.output_tokens,
            total_tokens: counts.input_tokens.saturating_add(counts.output_tokens),
            prompt_tokens_details: None,
            completion_tokens_details: None,
            passthrough: BTreeMap::new(),
        },
    };
    let full = chat_reply(&serde_json::to_vec(&reply)?, answered_at)?;
    exit.log_full_reply(&Arc::new(Mutex::new(state)), full);
    Ok(())
}
