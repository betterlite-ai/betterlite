use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::StreamItem;
use betterlite_logging::fields::response::ServedTexts;
use betterlite_logging::logging_streams::served_texts::StreamTexts;
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamLoggingJob;
use betterlite_models::decisions::Json;
use serde_json::Number;

use super::error::StreamWrapError;

// LiteLLM's logging object: model_call_details, the parked completion callback and the failure row
pub trait ParkedStreamLogging: Send + Sync {
    fn record_served_texts(&self, texts: Option<ServedTexts>);

    // The parked first argument, which discard_for_failure checks for a chat ModelResponse
    fn parked_assembled(&self) -> Option<Json>;

    // Both parked values, taken together; None when either is missing
    fn take_deferred(&self) -> Option<StreamLoggingJob>;

    fn clear_deferred(&self);

    fn schedule_deferred(&self, job: StreamLoggingJob);

    fn record_assembled_for_failure(&self, assembled: &Json);
}

// _record_served_stream_output: the text the client actually received, a raw frame contributing nothing
pub fn record_served(logging: Option<&dyn ParkedStreamLogging>, served_chunks: &[StreamItem]) {
    let Some(logging) = logging else {
        return;
    };
    let mut texts = StreamTexts::default();
    for chunk in served_chunks {
        let StreamItem::Json(value) = chunk else {
            continue;
        };
        texts.push(&guardrail_value_json(value));
    }
    logging.record_served_texts(texts.finish());
}

// _fire_deferred_stream_logging: it clears the parked callback before scheduling it, so a second fire does nothing
pub fn fire(logging: Option<&dyn ParkedStreamLogging>) {
    let Some(logging) = logging else {
        return;
    };
    let Some(job) = logging.take_deferred() else {
        return;
    };
    logging.schedule_deferred(job);
}

// _discard_deferred_stream_logging_for_failure: a proxy-only error over a chat ModelResponse bills the failure row
#[must_use]
pub fn discard_for_failure(
    logging: Option<&dyn ParkedStreamLogging>,
    error: &StreamWrapError,
) -> bool {
    let Some(logging) = logging else {
        return false;
    };
    let Some(assembled) = logging.parked_assembled() else {
        return false;
    };
    if !error.is_proxy_only() || !is_chat_model_response(&assembled) {
        return false;
    }
    logging.clear_deferred();
    logging.record_assembled_for_failure(&assembled);
    true
}

// isinstance(assembled, ModelResponse): the assembled chat completion, never a chunk or another shape
fn is_chat_model_response(assembled: &Json) -> bool {
    let Json::Object(fields) = assembled else {
        return false;
    };
    matches!(fields.get("object"), Some(Json::Text(object)) if object == "chat.completion")
}

fn guardrail_value_json(value: &GuardrailValue) -> Json {
    match value {
        GuardrailValue::Null => Json::Null,
        GuardrailValue::Boolean(flag) => Json::Bool(*flag),
        GuardrailValue::SignedInteger(number) => Json::Number(Number::from(*number)),
        GuardrailValue::UnsignedInteger(number) => Json::Number(Number::from(*number)),
        GuardrailValue::Decimal(number) => {
            Number::from_f64(*number).map_or(Json::Null, Json::Number)
        }
        GuardrailValue::Text(text) => Json::Text(text.clone()),
        GuardrailValue::Array(items) => {
            Json::List(items.iter().map(guardrail_value_json).collect())
        }
        GuardrailValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, item)| (key.clone(), guardrail_value_json(item)))
                .collect(),
        ),
    }
}
