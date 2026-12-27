use betterlite_cache::write_completion::stream::{CacheStreamAssembler, StreamAssembly};
use betterlite_logging::logging_streams::assembly::StreamAssemblyError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_streaming::collected_assembly::assemble_collected;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use chrono::Utc;

// stream_chunk_builder over the chunks the handler buffered, counted with the bundled tokenizer
pub(super) struct CollectedChunks<'counter> {
    pub(super) counter: &'counter CollectedCounter,
}

impl CacheStreamAssembler for CollectedChunks<'_> {
    fn assemble(&self, request: &StreamAssembly<'_>) -> Result<Option<Json>, StreamAssemblyError> {
        let mut chunks = Vec::with_capacity(request.chunks.len());
        for buffered in request.chunks {
            let chunk = serde_json::to_value(buffered)
                .and_then(serde_json::from_value::<Chunk>)
                .map_err(|source| StreamAssemblyError::Builder(Box::new(source)))?;
            chunks.push(chunk);
        }
        let assembled = assemble_collected(&chunks, self.counter, Utc::now().timestamp())
            .map_err(|source| StreamAssemblyError::Builder(Box::new(source)))?;
        let Some(response) = assembled else {
            return Ok(None);
        };
        let mut body = serde_json::to_value(&response)
            .and_then(serde_json::from_value::<JsonObject>)
            .map_err(|source| StreamAssemblyError::Builder(Box::new(source)))?;
        // model_dump_json leaves the response's private hidden params out of what the cache stores
        body.shift_remove("hidden_params");
        Ok(Some(Json::Object(body)))
    }
}
