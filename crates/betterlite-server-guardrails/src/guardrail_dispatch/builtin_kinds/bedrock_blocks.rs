use super::bedrock_convert::{epoch_seconds, failed};
use crate::guardrails::anthropic_translation::block_continuation::{
    BlockedException, build_block_sse_chunks,
};
use crate::guardrails::responses_translation::block_events::guardrail_json::blocked_original_response;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use betterlite_bedrock::guardrail_hooks::{
    chunks::StreamChunk,
    errors::{BlockedChat, BlockedMessage, HookFailure},
    response::chat_chunk,
};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use std::collections::BTreeMap;
use uuid::Uuid;
pub(super) fn block_sse_chunks(block: &BlockedMessage) -> Result<Vec<Vec<u8>>, HookFailure> {
    let encoded = serde_json::to_value(&block.original_response)
        .map_err(|error| failed(&error.to_string()))?;
    let message_id = format!("msg_{}", Uuid::new_v4());
    let original_response = blocked_original_response(Some(&encoded));
    let exception = BlockedException {
        message: &block.message,
        model: &block.model,
        message_id: &message_id,
        original_response: &original_response,
    };
    build_block_sse_chunks(&exception, false, None).map_err(|error| failed(&error.to_string()))
}
pub(super) fn block_chat_chunks(
    block: &BlockedChat,
    clock: &dyn InvocationClock,
) -> Result<Vec<StreamChunk>, HookFailure> {
    let text = |value: &str| GuardrailValue::Text(value.to_owned());
    let message = GuardrailValue::Object(BTreeMap::from([
        ("role".to_owned(), text("assistant")),
        ("content".to_owned(), text(&block.message)),
    ]));
    let choice = GuardrailValue::Object(BTreeMap::from([
        ("index".to_owned(), GuardrailValue::SignedInteger(0_i64)),
        ("message".to_owned(), message),
        ("finish_reason".to_owned(), text("content_filter")),
    ]));
    let mut body = BTreeMap::from([
        (
            "id".to_owned(),
            text(&format!("chatcmpl-{}", Uuid::new_v4())),
        ),
        ("object".to_owned(), text("chat.completion")),
        (
            "created".to_owned(),
            GuardrailValue::SignedInteger(epoch_seconds(clock.now())),
        ),
        (
            "model".to_owned(),
            text(block.model.as_deref().unwrap_or_default()),
        ),
        ("choices".to_owned(), GuardrailValue::Array(vec![choice])),
    ]);
    if let Some(usage) = &block.usage {
        body.insert("usage".to_owned(), usage.clone());
    }
    let chunk = chat_chunk(&GuardrailValue::Object(body))
        .ok_or_else(|| failed("the block reply could not be written as a stream chunk"))?;
    Ok(vec![chunk])
}
