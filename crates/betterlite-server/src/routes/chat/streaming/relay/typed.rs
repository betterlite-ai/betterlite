use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::stream::chunk::{Chunk, ChunkError};

// The typed delta rejects every key outside its seven, so a provider's other ones (provider_specific_fields included) leave the frame.
#[rustfmt::skip]
const TYPED_DELTA_KEYS: [&str; 7] = ["role", "content", "refusal", "tool_calls", "function_call", "reasoning_content", "thinking_blocks"];

// The event as the chunk the client parses, after each choice's delta is cut down to the keys the typed delta carries.
pub(super) fn frame(
    event: &[u8],
    model: &str,
    include_usage: bool,
) -> Result<Option<Chunk>, ChunkError> {
    let mut body: JsonObject = serde_json::from_slice(event)?;
    if let Some(Json::List(choices)) = body.get_mut("choices") {
        for choice in choices {
            let Json::Object(fields) = choice else {
                continue;
            };
            if let Some(Json::Object(delta)) = fields.get_mut("delta") {
                delta.retain(|name, _value| TYPED_DELTA_KEYS.contains(&name.as_str()));
            }
        }
    }
    Chunk::parse(&serde_json::to_vec(&body)?, model, include_usage)
}
