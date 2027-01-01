use super::LangfuseStreamAssembler;
use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_guardrails::anthropic_sse::assemble_anthropic_sse_stream::{
    SseAssembler, assemble_anthropic_sse_stream,
};
use betterlite_guardrails::anthropic_sse::sse_stream::parsed_sse_events;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::tool_permission_responses::stream_assembly::assemble_anthropic_chat;
use betterlite_guardrails::tool_permission_responses::stream_services::StreamServices;
use betterlite_logging::otel::content_projections::StreamOutputAssembler;
use betterlite_logging::otel::model::utils::coercion::OtelModelValue;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::Response;
use betterlite_streaming::streamed_response_assembly::{Request, stream_chunk_builder};
use betterlite_tokenizer::count::request::Message;
use futures_util::FutureExt as _;
use tokio::sync::OnceCell;

// ResponseRecord omits fields Langfuse reads from the complete chat object.
struct Anthropic<'ids> {
    ids: &'ids dyn IdSource,
    now: i64,
    output: OnceCell<OtelModelValue>,
}
impl SseAssembler for Anthropic<'_> {
    async fn assemble(&self, sse_stream: &str, _model: &str) -> Option<ResponseRecord> {
        let events = parsed_sse_events(sse_stream);
        let services = StreamServices {
            costs: &NoCosts,
            counter: &CollectedCounter::bundled()?,
            redactor: silent_hooks().ok()?.redactor,
            ids: self.ids,
            now: self.now,
        };
        let response = assemble_anthropic_chat(&events, &services).await?;
        let encoded = serde_json::to_vec(&response).ok()?;
        let record = serde_json::from_slice(&encoded).ok()?;
        self.output
            .set(serde_json::from_slice(&encoded).ok()?)
            .ok()?;
        Some(record)
    }
}
impl<I: IdSource> StreamOutputAssembler for LangfuseStreamAssembler<I> {
    fn assemble_sse(&self, frames: &[Vec<u8>]) -> Option<OtelModelValue> {
        let items: Vec<_> = frames.iter().cloned().map(StreamItem::Bytes).collect();
        let assembler = Anthropic {
            ids: &self.ids,
            now: (self.now)(),
            output: OnceCell::new(),
        };
        // Both builders use only local services, with no logging or I/O to await.
        assemble_anthropic_sse_stream(&items, &assembler, false).now_or_never()??;
        assembler.output.into_inner()
    }
    fn assemble_chat(
        &self,
        chunks: &[OtelModelValue],
        messages: Option<&[OtelModelValue]>,
    ) -> Option<OtelModelValue> {
        let parsed: Vec<Chunk> = transcode(chunks).ok()?;
        let prompts: Option<Vec<Message>> = transcode(&messages).ok()?;
        let request = Request {
            chunks: Some(&parsed),
            messages: prompts.as_deref(),
            count_prompt_tokens: None,
            logging: None,
            costs: &NoCosts,
            counter: &CollectedCounter::bundled()?,
            metadata: None,
            now: (self.now)(),
        };
        let Response::Chat(chat) = stream_chunk_builder(&request, &silent_hooks().ok()?)
            .now_or_never()?
            .ok()??
        else {
            return None;
        };
        transcode(&chat).ok()
    }
}
