use std::future::Future;
use std::sync::Arc;
use std::time::SystemTime;

use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_guardrails::anthropic_sse::assemble_anthropic_sse_stream::{
    SseAssembler, assemble_anthropic_sse_stream,
};
use betterlite_guardrails::anthropic_sse::sse_stream::parsed_sse_events;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::tool_permission_responses::stream_assembly::assemble_anthropic_chat;
use betterlite_guardrails::tool_permission_responses::stream_services::StreamServices;
use betterlite_logging::otel::content_projections::StreamOutputAssembler;
use betterlite_logging::otel::model::utils::coercion::OtelModelValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::NoCosts;
use betterlite_streaming::streamed_response_assembly::response::ChatResponse;
use chrono::Utc;
use futures_util::FutureExt as _;
use serde::de::DeserializeOwned;
use tokio::sync::OnceCell;

use crate::app::inference::chat_stream::assembly::assembled_chunks;

// B3857's port: LiteLLM assembles the relayed stream synchronously, and the bundled counter's futures are ready in one poll
pub struct LangfuseStreamAssembler;

// ResponseRecord drops the message role LiteLLM's response_output dumps, so the assembled chat is kept beside it
struct KeptChat<'services, 'ids> {
    services: &'services StreamServices<'ids>,
    chat: OnceCell<ChatResponse>,
}

impl SseAssembler for KeptChat<'_, '_> {
    fn assemble(
        &self,
        sse_stream: &str,
        _model: &str,
    ) -> impl Future<Output = Option<ResponseRecord>> + Send {
        let events = parsed_sse_events(sse_stream);
        async move {
            let chat = assemble_anthropic_chat(&events, self.services).await?;
            let encoded = serde_json::to_string(&chat).ok()?;
            let record = serde_json::from_str(&encoded).ok()?;
            self.chat.set(chat).ok()?;
            Some(record)
        }
    }
}

impl StreamOutputAssembler for LangfuseStreamAssembler {
    fn assemble_sse(&self, frames: &[Vec<u8>]) -> Option<OtelModelValue> {
        let items: Vec<StreamItem> = frames.iter().cloned().map(StreamItem::Bytes).collect();
        let counter = CollectedCounter::bundled()?;
        let services = StreamServices {
            costs: &NoCosts,
            counter: &counter,
            redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).ok()?),
            ids: &UuidV4,
            now: Utc::now().timestamp(),
        };
        let kept = KeptChat {
            services: &services,
            chat: OnceCell::new(),
        };
        assemble_anthropic_sse_stream(&items, &kept, false).now_or_never()??;
        let chat = kept.chat.into_inner()?;
        serde_json::to_value(&chat)
            .and_then(serde_json::from_value)
            .ok()
    }

    fn assemble_chat(
        &self,
        chunks: &[OtelModelValue],
        messages: Option<&[OtelModelValue]>,
    ) -> Option<OtelModelValue> {
        let records: Vec<JsonObject> = converted(chunks).ok()?;
        let listed: Option<Vec<Json>> = messages.map(converted).transpose().ok()?;
        let assembled = assembled_chunks(&records, listed.as_deref(), SystemTime::now())
            .now_or_never()?
            .ok()??;
        serde_json::to_value(&assembled)
            .and_then(serde_json::from_value)
            .ok()
    }
}

// the logged chunks and messages are the same JSON the builder reads, in the value type the OTel model carries
fn converted<T>(values: &[OtelModelValue]) -> Result<Vec<T>, serde_json::Error>
where
    T: DeserializeOwned,
{
    values
        .iter()
        .map(|value| serde_json::to_value(value).and_then(serde_json::from_value))
        .collect()
}
