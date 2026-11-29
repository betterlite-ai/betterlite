use super::collector::StreamLogAssembler;
use betterlite_models::decisions::Json;
use betterlite_openai::passthrough::transformation::types::PassthroughLogging;
use betterlite_streaming::collected_assembly::assemble_collected;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::{ChatResponse, Response};
use indexmap::IndexMap;
// LiteLLM's stream_chunk_builder over the chunks the event-stream collector decoded
pub struct PassthroughStreamAssembler {
    pub counter: CollectedCounter,
}
impl StreamLogAssembler for PassthroughStreamAssembler {
    fn assemble(
        &self,
        chunks: &[StreamChunk],
        _logging_obj: &mut dyn PassthroughLogging,
    ) -> Option<Json> {
        let declared = declared_chunks(chunks);
        let assembled = assemble_collected(&declared, &self.counter, system_instant().seconds);
        match assembled {
            Ok(Some(Response::Chat(chat))) => chat_body(&chat),
            Ok(Some(Response::Text(_text))) => {
                tracing::warn!(
                    "Unable to build complete streaming response for Bedrock passthrough endpoint: the stream is a text completion"
                );
                None
            }
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(
                    "Unable to build complete streaming response for Bedrock passthrough endpoint: {error}"
                );
                None
            }
        }
    }
}
// The builder reads its own flattened chunk record, and the decoded chunk is that record's source shape.
fn declared_chunks(chunks: &[StreamChunk]) -> Vec<Chunk> {
    let mut declared = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let converted = serde_json::to_value(chunk).and_then(serde_json::from_value);
        match converted {
            Ok(converted) => declared.push(converted),
            Err(error) => {
                tracing::warn!(
                    "a collected Bedrock passthrough chunk could not be converted: {error}"
                );
            }
        }
    }
    declared
}
// LiteLLM dumps the streamed ModelResponse without its private _hidden_params, as the relay's own stream log does.
fn chat_body(chat: &ChatResponse) -> Option<Json> {
    let encoded = match serde_json::to_value(chat) {
        Ok(encoded) => encoded,
        Err(error) => {
            tracing::warn!(
                "the assembled Bedrock passthrough response could not be encoded: {error}"
            );
            return None;
        }
    };
    let mut body: IndexMap<String, Json> = match serde_json::from_value(encoded) {
        Ok(body) => body,
        Err(error) => {
            tracing::warn!("the assembled Bedrock passthrough response could not be read: {error}");
            return None;
        }
    };
    let Some(hidden) = body.shift_remove("hidden_params") else {
        return Some(Json::Object(body));
    };
    body.insert(String::from("_hidden_params"), hidden);
    Some(Json::Object(body))
}
