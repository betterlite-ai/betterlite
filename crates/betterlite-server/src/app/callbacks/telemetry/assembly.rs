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
use std::sync::Mutex;

impl<I: IdSource> StreamOutputAssembler for LangfuseStreamAssembler<I> {
    fn assemble_sse(&self, frames: &[Vec<u8>]) -> Option<OtelModelValue> {
        let items: Vec<_> = frames.iter().cloned().map(StreamItem::Bytes).collect();
        let output = AnthropicOutput((self.now)(), &self.ids, Mutex::new(None));
        assemble_anthropic_sse_stream(&items, &output, false).now_or_never()??;
        output.2.into_inner().ok()?
    }

    fn assemble_chat(
        &self,
        chunks: &[OtelModelValue],
        messages: Option<&[OtelModelValue]>,
    ) -> Option<OtelModelValue> {
        let records: Vec<Chunk> = transcode(chunks).ok()?;
        let turns: Option<Vec<Message>> = transcode(&messages).ok()?;
        let counter = CollectedCounter::bundled()?;
        let request = Request {
            chunks: Some(&records),
            messages: turns.as_deref(),
            count_prompt_tokens: None,
            logging: None,
            costs: &NoCosts,
            counter: &counter,
            metadata: None,
            now: (self.now)(),
        };
        let hooks = silent_hooks().ok()?;
        let response = stream_chunk_builder(&request, &hooks)
            .now_or_never()?
            .ok()??;
        match response {
            Response::Chat(chat) => transcode(&chat).ok(),
            Response::Text(_) => None,
        }
    }
}

// ResponseRecord is a read-only projection, so keep the full chat output for the observation.
struct AnthropicOutput<'ids>(i64, &'ids dyn IdSource, Mutex<Option<OtelModelValue>>);

impl SseAssembler for AnthropicOutput<'_> {
    async fn assemble(&self, sse_stream: &str, _model: &str) -> Option<ResponseRecord> {
        let events = parsed_sse_events(sse_stream);
        let counter = CollectedCounter::bundled()?;
        let services = StreamServices {
            costs: &NoCosts,
            counter: &counter,
            redactor: silent_hooks().ok()?.redactor,
            ids: self.1,
            now: self.0,
        };
        let chat = assemble_anthropic_chat(&events, &services).await?;
        let record = transcode(&chat).ok()?;
        *self.2.lock().ok()? = Some(transcode(&chat).ok()?);
        Some(record)
    }
}
