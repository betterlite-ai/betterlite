use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;
use betterlite_bedrock::guardrail_hooks::{
    chunks::StreamChunk,
    errors::{HookFailure, ModifyFailure, detail_message},
};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_guardrails::bedrock_message_selection::wire::Message as WireMessage;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::{GuardrailFailure, ModifyResponseFailure};
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::{SystemTime, UNIX_EPOCH};
pub(super) fn guardrail_to_hook(failure: GuardrailFailure) -> HookFailure {
    match failure {
        GuardrailFailure::ModifyResponse(modify) => modify_to_hook(modify),
        GuardrailFailure::HttpObject { status, detail } => {
            rejected_hook(status, GuardrailValue::Object(detail.into_iter().collect()))
        }
        GuardrailFailure::Http { status, detail } => {
            rejected_hook(status, GuardrailValue::Text(detail))
        }
        other => failed(&other.to_string()),
    }
}
pub(super) fn hook_to_guardrail(
    failure: HookFailure,
    base: &GuardrailBase,
    data: &Object,
) -> GuardrailFailure {
    match failure {
        HookFailure::ModifyResponse(modify) => modify_to_guardrail(modify, base, data),
        HookFailure::Rejected { status, detail } => rejected_guardrail(status, detail),
        HookFailure::Failed { message } => GuardrailFailure::Http {
            status: 500,
            detail: message,
        },
    }
}

fn modify_to_hook(modify: Box<ModifyResponseFailure>) -> HookFailure {
    HookFailure::ModifyResponse(Box::new(ModifyFailure {
        message: modify.message,
        model: Some(modify.model),
        original_response: modify.original_response,
    }))
}

fn rejected_hook(status: u16, detail: GuardrailValue) -> HookFailure {
    HookFailure::Rejected { status, detail }
}

fn modify_to_guardrail(
    modify: Box<ModifyFailure>,
    base: &GuardrailBase,
    data: &Object,
) -> GuardrailFailure {
    let model = modify.model.unwrap_or_else(|| model_of(data));
    GuardrailFailure::ModifyResponse(Box::new(ModifyResponseFailure {
        message: modify.message,
        model,
        request_data: data.clone(),
        guardrail_name: base.settings.guardrail_name.clone(),
        detection_info: BTreeMap::new(),
        original_response: modify.original_response,
    }))
}

fn rejected_guardrail(status: u16, detail: GuardrailValue) -> GuardrailFailure {
    match detail {
        GuardrailValue::Object(fields) => GuardrailFailure::HttpObject {
            status,
            detail: fields.into_iter().collect(),
        },
        other => GuardrailFailure::Http {
            status,
            detail: detail_message(&other),
        },
    }
}
fn model_of(data: &Object) -> String {
    if let Some(GuardrailValue::Text(model)) = data.get("model")
        && !model.is_empty()
    {
        return model.clone();
    }
    "bedrock-guardrail".to_owned()
}
pub(super) fn to_guardrail<T>(value: &T) -> Option<GuardrailValue>
where
    T: Serialize + ?Sized,
{
    serde_json::from_value(serde_json::to_value(value).ok()?).ok()
}
pub(super) fn to_guardrail_list<T>(values: &[T]) -> Option<Vec<GuardrailValue>>
where
    T: Serialize,
{
    serde_json::from_value(serde_json::to_value(values).ok()?).ok()
}
pub(super) fn from_guardrail<T>(value: &GuardrailValue) -> Option<T>
where
    T: DeserializeOwned,
{
    serde_json::from_value(serde_json::to_value(value).ok()?).ok()
}
pub(super) fn values_to_wire(messages: &[GuardrailValue]) -> Option<Vec<WireMessage>> {
    serde_json::from_str(&serde_json::to_string(messages).ok()?).ok()
}
pub(super) fn chunk_item(chunk: StreamChunk) -> StreamItem {
    match chunk {
        StreamChunk::Json(value) => StreamItem::Json(value),
        StreamChunk::Bytes(bytes) => StreamItem::Bytes(bytes),
    }
}
pub(super) fn item_chunk(item: StreamItem) -> StreamChunk {
    match item {
        StreamItem::Json(value) => StreamChunk::Json(value),
        StreamItem::Bytes(bytes) => StreamChunk::Bytes(bytes),
    }
}
pub(super) fn record_view(record: &ResponseRecord) -> GuardrailValue {
    let choices = record
        .choices
        .iter()
        .enumerate()
        .map(|(index, choice)| {
            serde_json::json!({
                "index": u64::try_from(index).unwrap_or_default(),
                "message": {"role": "assistant", "content": choice.message.content.as_deref()},
                "finish_reason": choice.finish_reason.as_deref(),
            })
        })
        .collect::<Vec<_>>();
    let encoded = serde_json::json!({
        "id": record.id.as_str(),
        "object": "chat.completion",
        "model": record.model.as_str(),
        "choices": choices,
    });
    serde_json::from_value(encoded).unwrap_or(GuardrailValue::Null)
}
pub(super) fn stream_error(error: StreamHookError<Infallible>) -> HookFailure {
    match error {
        StreamHookError::InvalidFlag(invalid) => failed(&format!(
            "the guardrail streaming flag {} is invalid",
            invalid.name
        )),
        StreamHookError::Gate { source } => guardrail_to_hook(GuardrailFailure::from(source)),
        StreamHookError::Loop(
            StreamLoopError::Guardrail { source } | StreamLoopError::Block { source },
        ) => guardrail_to_hook(source),
        StreamHookError::Loop(StreamLoopError::Http { source }) => failed(&source.to_string()),
        StreamHookError::Loop(StreamLoopError::Source { source }) => match source {},
    }
}
pub(super) fn failed(message: &str) -> HookFailure {
    HookFailure::Failed {
        message: message.to_owned(),
    }
}
pub(super) fn epoch_seconds(now: SystemTime) -> i64 {
    match now.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        Err(_before_epoch) => 0_i64,
    }
}
