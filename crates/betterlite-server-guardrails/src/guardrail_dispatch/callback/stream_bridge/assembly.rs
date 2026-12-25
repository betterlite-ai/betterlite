use std::future::Future;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_guardrails::anthropic_sse::is_anthropic_sse_stream::is_anthropic_sse_stream as sse_surface;
use betterlite_guardrails::anthropic_sse::model_response_text::model_response_text as record_text;
use betterlite_guardrails::anthropic_sse::sse_chunks_from_response::sse_chunks_from_response as response_chunks;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::presidio_response::wire::ChatModelResponse;
use betterlite_guardrails::presidio_streams::assembly::StreamAssembly;
use betterlite_guardrails::tool_permission_responses::reconstruct::reconstruct_chunk;
use serde_json::value::RawValue;

use self::records::{AssemblyFailure, anthropic_response, chunk_response};
use crate::guardrail_dispatch::ports::StreamParts;
use crate::guardrails::responses_translation::block_events::guardrail_json::to_guardrail;

mod records;
mod tests;

pub(super) struct GuardStreamAssembly {
    pub(super) parts: Arc<StreamParts>,
    pub(super) now: i64,
}

impl StreamAssembly for GuardStreamAssembly {
    type Error = AssemblyFailure;

    fn is_anthropic_sse_stream(&self, chunk: &[u8]) -> bool {
        let items = [StreamItem::Bytes(chunk.to_vec())];
        sse_surface(&items)
    }

    fn stream_chunk_builder(
        &self,
        chunks: &[Box<RawValue>],
        messages: Option<&RawValue>,
    ) -> impl Future<Output = Result<Option<ChatModelResponse>, AssemblyFailure>> + Send {
        let owned_chunks = chunks.to_vec();
        let owned_messages = messages.map(ToOwned::to_owned);
        let parts = Arc::clone(&self.parts);
        let now = self.now;
        async move {
            let shared = parts.as_ref();
            chunk_response(&owned_chunks, owned_messages.as_deref(), shared, now).await
        }
    }

    fn convert_to_streaming(
        &self,
        response: &ChatModelResponse,
    ) -> Result<Box<RawValue>, AssemblyFailure> {
        let value: JsonValue =
            serde_json::to_value(response).map_err(|source| AssemblyFailure::Encode { source })?;
        let GuardrailValue::Object(object) = to_guardrail(&value) else {
            return Err(AssemblyFailure::Shape);
        };
        let chunk = reconstruct_chunk(&object);
        let encoded =
            serde_json::to_string(&chunk).map_err(|source| AssemblyFailure::Encode { source })?;
        RawValue::from_string(encoded).map_err(|source| AssemblyFailure::Decode { source })
    }

    fn assemble_anthropic_sse_stream(
        &self,
        chunks: &[Vec<u8>],
    ) -> impl Future<Output = Option<ChatModelResponse>> + Send {
        let owned_chunks = chunks.to_vec();
        let parts = Arc::clone(&self.parts);
        let now = self.now;
        async move { anthropic_response(&owned_chunks, parts, now).await }
    }

    fn model_response_text(&self, response: &ChatModelResponse) -> String {
        let Ok(encoded) = serde_json::to_string(response) else {
            return String::new();
        };
        let Ok(record) = serde_json::from_str::<ResponseRecord>(&encoded) else {
            return String::new();
        };
        record_text(&record)
    }

    fn anthropic_sse_chunks(
        &self,
        response: &ChatModelResponse,
    ) -> Result<Vec<Vec<u8>>, AssemblyFailure> {
        let encoded =
            serde_json::to_string(response).map_err(|source| AssemblyFailure::Record { source })?;
        let record = serde_json::from_str::<ResponseRecord>(&encoded)
            .map_err(|source| AssemblyFailure::Record { source })?;
        response_chunks(&record).map_err(AssemblyFailure::Sse)
    }
}
