use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk as ShapedChunk;
use betterlite_streaming::stream_chunk_shaping::usage_totals::calculate_total_usage;
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::{Request, stream_chunk_builder};
use betterlite_tokenizer::count::request::Message;

use crate::stream_cleanup::ports::CleanupError;

// litellm.stream_chunk_builder(chunks, messages) over the chunks the relay handed the generator
pub(super) async fn assembled_chunks(
    chunks: &[JsonObject],
    messages: Option<&[Json]>,
) -> Result<Option<JsonObject>, CleanupError> {
    let records = chunks
        .iter()
        .map(|chunk| serde_json::to_value(chunk).and_then(serde_json::from_value::<Chunk>))
        .collect::<Result<Vec<Chunk>, serde_json::Error>>()
        .map_err(|error| CleanupError::Port(error.to_string()))?;
    let typed = typed_messages(messages);
    let counter = CollectedCounter::bundled().ok_or_else(|| {
        CleanupError::Port("the bundled token counter could not be loaded".to_owned())
    })?;
    let hooks = silent_hooks().map_err(|error| CleanupError::Port(error.to_string()))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0_u64, Duration::as_secs);
    let request = Request {
        chunks: Some(&records),
        messages: typed.as_deref(),
        count_prompt_tokens: None,
        logging: None,
        costs: &NoCosts,
        counter: &counter,
        metadata: None,
        now: i64::try_from(now).unwrap_or(i64::MAX),
    };
    let Some(response) = stream_chunk_builder(&request, &hooks)
        .await
        .map_err(|error| CleanupError::Port(error.to_string()))?
    else {
        return Ok(None);
    };
    let mut body = serde_json::to_value(&response)
        .and_then(serde_json::from_value::<JsonObject>)
        .map_err(|error| CleanupError::Port(error.to_string()))?;
    // the builder's hidden params leave the dump as LiteLLM's private _hidden_params
    if let Some(hidden) = body.shift_remove("hidden_params") {
        body.insert("_hidden_params".to_owned(), hidden);
    }
    Ok(Some(body))
}

// a message the tokenizer cannot read is left out, as LiteLLM's counter skips what it cannot count
fn typed_messages(messages: Option<&[Json]>) -> Option<Vec<Message>> {
    let listed = messages?;
    let typed = listed
        .iter()
        .filter_map(|message| {
            serde_json::to_value(message)
                .and_then(serde_json::from_value::<Message>)
                .ok()
        })
        .collect();
    Some(typed)
}

// calculate_total_usage(chunks) in a response of its own, the end of stream's answer when the builder fails
pub(super) fn summed_usage(chunks: &[JsonObject]) -> JsonObject {
    let mut shaped: Vec<ShapedChunk> = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        // a ModelResponseStream always carries its hidden params, which the relayed JSON leaves out
        let mut fields = chunk.clone();
        if !fields.contains_key("hidden_params") {
            fields.insert("hidden_params".to_owned(), Json::Object(JsonObject::new()));
        }
        let parsed = serde_json::to_value(&fields).and_then(serde_json::from_value::<ShapedChunk>);
        if let Ok(record) = parsed {
            shaped.push(record);
        }
    }
    let usage = serde_json::to_value(calculate_total_usage(&shaped))
        .and_then(serde_json::from_value::<Json>)
        .unwrap_or(Json::Null);
    JsonObject::from([("usage".to_owned(), usage)])
}
