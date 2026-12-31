use betterlite_a2a::streaming_iterator::DEFAULT_MAX_RETAINED_BYTES;
use betterlite_models::decisions::Json;
use betterlite_proxy::agent_endpoints::a2a_stream::framing::INTERNAL_ERROR;

use crate::app::inference::router_routing::failure::stream_failure;
use crate::sse_data_generator::types::StreamFailure;
use crate::stream_chunks::serialize::chunk_response_text;
use crate::stream_chunks::{ChunkKind, StreamItem};

// The generator appends the edited chunk, so measuring only the incoming event misses callback expansions.
pub(crate) fn check_history(item: &StreamItem, retained: usize) -> Result<(), StreamFailure> {
    let StreamItem::Chunk(chunk) = item else {
        return Ok(());
    };
    let added = match chunk.kind {
        ChunkKind::ModelStream | ChunkKind::ModelFull => chunk_response_text(chunk).len(),
        ChunkKind::Plain | ChunkKind::Event => match chunk.body.get("content") {
            Some(Json::Text(text)) => text.len(),
            None | Some(Json::Null) => 0,
            Some(other) => serde_json::to_string(other)
                .map_err(|error| stream_failure(error.to_string()))?
                .len(),
        },
    };
    if retained.saturating_add(added) > DEFAULT_MAX_RETAINED_BYTES {
        return Err(stream_failure(format!(
            "A2A streaming hook content exceeds {DEFAULT_MAX_RETAINED_BYTES} bytes"
        )));
    }
    Ok(())
}

// The message SDK raises internal errors. A subscription, by contrast, relays its upstream error objects unchanged.
pub(crate) fn message_result(item: StreamItem) -> Result<StreamItem, StreamFailure> {
    if let StreamItem::Chunk(chunk) = &item
        && let Some(Json::Object(error)) = chunk.body.get("error")
        && matches!(error.get("code"), Some(Json::Number(code)) if code.as_i64() == Some(INTERNAL_ERROR))
        && let Some(Json::Text(message)) = error.get("message")
    {
        return Err(stream_failure(message.clone()));
    }
    Ok(item)
}
