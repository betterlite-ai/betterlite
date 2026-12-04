use betterlite_streaming::stream_chunk_shaping::records::{JsonObject, StreamChunk};

use crate::api::chat_mcp_plans::metadata::McpMetadata;

use super::error::ChatMcpError;
use super::records::Completion;

pub(super) fn completion_metadata(
    response: &mut Completion,
    metadata: &McpMetadata,
) -> Result<(), ChatMcpError> {
    let added: JsonObject = serde_json::from_value(serde_json::to_value(metadata)?)?;
    if added.is_empty() {
        return Ok(());
    }
    for choice in &mut response.choices {
        let fields = choice
            .message
            .passthrough
            .shift_remove("provider_specific_fields");
        let mut existing: JsonObject = fields
            .filter(|value| !value.is_null())
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        existing.extend(added.clone());
        choice.message.passthrough.insert(
            "provider_specific_fields".to_owned(),
            serde_json::to_value(existing)?,
        );
    }
    Ok(())
}

pub(super) fn chunk_metadata(
    chunk: &mut StreamChunk,
    metadata: &McpMetadata,
) -> Result<(), ChatMcpError> {
    let added: JsonObject = serde_json::from_value(serde_json::to_value(metadata)?)?;
    for choice in &mut chunk.choices {
        choice
            .delta
            .provider_specific_fields
            .get_or_insert_with(JsonObject::new)
            .extend(added.clone());
    }
    Ok(())
}
