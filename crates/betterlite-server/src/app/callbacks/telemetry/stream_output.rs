use std::sync::Arc;
use std::time::SystemTime;

use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_guardrails::anthropic_sse::sse_stream::{
    anthropic_message_start, joined_sse_stream, parsed_sse_events,
};
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::tool_permission_responses::stream_assembly::assemble_anthropic_chat;
use betterlite_guardrails::tool_permission_responses::stream_services::StreamServices;
use betterlite_logging::http_analytics_loggers::clock::WallClock;
use betterlite_logging::otel::content_projections::StreamOutputAssembler;
use betterlite_logging::otel::model::utils::coercion::OtelModelValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::secret::Redactor;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::NoCosts;
use futures_util::FutureExt as _;
use serde::de::DeserializeOwned;

use crate::app::inference::chat_stream::assembly::assembled_chunks;

// B3857's port: LiteLLM assembles the relayed stream synchronously, and the bundled counter's futures are ready in one poll
pub struct LangfuseStreamAssembler {
    pub redactor: Arc<Redactor>,
    pub clock: Arc<dyn WallClock>,
}

impl StreamOutputAssembler for LangfuseStreamAssembler {
    fn assemble_sse(&self, frames: &[Vec<u8>]) -> Option<OtelModelValue> {
        let items: Vec<StreamItem> = frames.iter().cloned().map(StreamItem::Bytes).collect();
        let sse_stream = joined_sse_stream(&items)?;
        let events = parsed_sse_events(&sse_stream);
        // assemble_anthropic_sse_stream gives None before assembling when no message_start opened the stream
        anthropic_message_start(&events)?;
        let counter = CollectedCounter::bundled()?;
        let services = StreamServices {
            costs: &NoCosts,
            counter: &counter,
            redactor: Arc::clone(&self.redactor),
            ids: &UuidV4,
            now: self.clock.now_utc().timestamp(),
        };
        let chat = assemble_anthropic_chat(&events, &services).now_or_never()??;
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
        let now = SystemTime::from(self.clock.now_utc());
        let assembled = assembled_chunks(&records, listed.as_deref(), now)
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
