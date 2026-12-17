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
use betterlite_guardrails::guardrail_message_scope::blocked_usage::OriginalResponse;
use std::collections::BTreeMap;
use uuid::Uuid;
pub(super) fn block_sse_chunks(block: &BlockedMessage) -> Result<Vec<Vec<u8>>, HookFailure> {
    let encoded = serde_json::to_value(&block.original_response)
        .map_err(|error| failed(&error.to_string()))?;
    let message_id = encoded
        .get("id")
        .and_then(|value| value.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or("msg_guardrail");
    let original_response: OriginalResponse = blocked_original_response(Some(&encoded));
    let exception = BlockedException {
        message: &block.message,
        model: &block.model,
        message_id,
        original_response: &original_response,
    };
    build_block_sse_chunks(&exception, false, None).map_err(|error| failed(&error.to_string()))
}
pub(super) fn block_chat_chunks(
    block: &BlockedChat,
    clock: &dyn InvocationClock,
) -> Result<Vec<StreamChunk>, HookFailure> {
    let id = Uuid::new_v4();
    let encoded = serde_json::json!({
        "id": format!("chatcmpl-{id}"),
        "object": "chat.completion",
        "created": epoch_seconds(clock.now()),
        "model": block.model.clone().unwrap_or_default(),
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": block.message.clone()},
            "finish_reason": "stop",
        }],
    });
    let mut body: BTreeMap<String, GuardrailValue> =
        serde_json::from_value(encoded).map_err(|error| failed(&error.to_string()))?;
    if let Some(usage) = &block.usage {
        body.insert("usage".to_owned(), usage.clone());
    }
    let chunk = chat_chunk(&GuardrailValue::Object(body))
        .ok_or_else(|| failed("the block reply could not be written as a stream chunk"))?;
    Ok(vec![chunk])
}
