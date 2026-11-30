use rust_decimal::Decimal;

use crate::errors::HarnessError;
use crate::events::RunResult;
use crate::session::output::parse_output;
use crate::session_runtime::endpoint::UsageCounters;
use crate::session_runtime::error::SessionRuntimeError;
use crate::types::{JsonObject, StopReason, Usage};

pub(super) enum EndReason {
    MaxTurns,
    Timeout,
    Cancelled,
    RuntimeError(String),
}

impl EndReason {
    pub(super) const fn stop_reason(&self, cancelled: bool) -> StopReason {
        match self {
            Self::RuntimeError(_) => StopReason::RuntimeError,
            Self::Cancelled => StopReason::Cancelled,
            Self::MaxTurns => {
                if cancelled {
                    StopReason::Cancelled
                } else {
                    StopReason::MaxTurns
                }
            }
            Self::Timeout => {
                if cancelled {
                    StopReason::Cancelled
                } else {
                    StopReason::Timeout
                }
            }
        }
    }

    pub(super) const fn error_text(&self) -> Option<&str> {
        match self {
            Self::RuntimeError(text) => Some(text.as_str()),
            Self::MaxTurns | Self::Timeout | Self::Cancelled => None,
        }
    }
}

pub(super) struct OutputFailure {
    pub(super) message: String,
    pub(super) raw: String,
}

pub(super) fn build_text(final_text: &str, streamed: &str, error: Option<&str>) -> String {
    let text = if final_text.is_empty() {
        streamed
    } else {
        final_text
    };
    match error {
        None => text.to_owned(),
        Some(message) if text.is_empty() => message.to_owned(),
        Some(message) => format!("{text}\n\n{message}"),
    }
}

pub(super) fn usage_delta(before: UsageCounters, after: UsageCounters) -> (Usage, Decimal) {
    let usage = Usage {
        input_tokens: after
            .usage
            .input_tokens
            .saturating_sub(before.usage.input_tokens),
        output_tokens: after
            .usage
            .output_tokens
            .saturating_sub(before.usage.output_tokens),
        calls: after.usage.calls.saturating_sub(before.usage.calls),
    };
    let cost = after.cost.saturating_sub(before.cost).max(Decimal::ZERO);
    (usage, cost)
}

pub(super) fn structured_output(
    schema: Option<&JsonObject>,
    stop_reason: StopReason,
    output_json: Option<&str>,
    text: &str,
) -> (Option<JsonObject>, Option<OutputFailure>) {
    if schema.is_none() || stop_reason != StopReason::Done {
        return (None, None);
    }
    match parse_output::<JsonObject>(output_json, text) {
        Ok(output) => (Some(output), None),
        Err(error) => {
            let raw = output_json
                .filter(|value| !value.is_empty())
                .map_or_else(|| text.to_owned(), str::to_owned);
            let failure = OutputFailure {
                message: error.to_string(),
                raw,
            };
            (None, Some(failure))
        }
    }
}

pub(super) fn output_error(
    invalid: Option<OutputFailure>,
    result: RunResult,
) -> Result<(), SessionRuntimeError> {
    let Some(failure) = invalid else {
        return Ok(());
    };
    Err(SessionRuntimeError::Harness(HarnessError::OutputInvalid {
        message: failure.message,
        raw: failure.raw,
        result: Some(Box::new(result)),
    }))
}
