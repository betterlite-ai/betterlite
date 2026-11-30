use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_base::failure::{GuardrailFailure, ModifyResponseFailure};
use betterlite_guardrails::guardrail_translation::GuardrailToApply as BaseGuardrailToApply;

use betterlite_server_base::sse_error_frames::exception_detail_parts;

pub mod anthropic;
pub mod chat;
pub mod responses;
pub mod stamps;
pub mod tables;
pub mod undeliverable;

mod tests;

// `pub use betterlite_guardrails::guardrail_translation::GuardrailToApply` cannot pass clippy::pub_use, so this alias names the same type.
pub type GuardrailToApply<G> = BaseGuardrailToApply<G>;

pub(crate) const UNKNOWN_GUARDRAIL_NAME: &str = "unknown";

// The status and detail LiteLLM's sse_error_payload and build_stream_error_items read off the exception
#[must_use]
pub(crate) fn failure_parts(failure: &GuardrailFailure) -> Option<(u16, JsonValue)> {
    match failure {
        GuardrailFailure::Http { status, detail } => {
            Some((*status, JsonValue::String(detail.clone())))
        }
        GuardrailFailure::HttpObject { status, detail } => {
            let fields: BTreeMap<String, GuardrailValue> = detail
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            let encoded = serde_json::to_value(GuardrailValue::Object(fields)).ok()?;
            Some((*status, encoded))
        }
        GuardrailFailure::ModifyResponse(details) => {
            Some((400, JsonValue::String(details.message.clone())))
        }
        GuardrailFailure::GuardrailRaised { status_code, .. }
        | GuardrailFailure::BlockedPii { status_code, .. } => {
            Some((*status_code, JsonValue::String(failure.to_string())))
        }
        GuardrailFailure::SensitiveDataRoute(_)
        | GuardrailFailure::Undeliverable(_)
        | GuardrailFailure::Other(_) => None,
    }
}

// LiteLLM's serialize_http_exception_detail: the message an in-stream error frame carries
#[must_use]
pub(crate) fn failure_message(failure: &GuardrailFailure) -> Option<(u16, String)> {
    let (status, detail) = failure_parts(failure)?;
    let (message, _) = exception_detail_parts(&detail);
    Some((status, message))
}

// Only a ModifyResponse block synthesizes a terminator stream; every other failure travels as an error frame
#[must_use]
pub(crate) fn modify_response(failure: &GuardrailFailure) -> Option<&ModifyResponseFailure> {
    match failure {
        GuardrailFailure::ModifyResponse(details) => Some(details),
        GuardrailFailure::GuardrailRaised { .. }
        | GuardrailFailure::BlockedPii { .. }
        | GuardrailFailure::SensitiveDataRoute(_)
        | GuardrailFailure::Http { .. }
        | GuardrailFailure::HttpObject { .. }
        | GuardrailFailure::Undeliverable(_)
        | GuardrailFailure::Other(_) => None,
    }
}
