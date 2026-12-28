use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_core::api::chat_response_stream_tools::fields::list;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::stream::chunk::Chunk as ClientFrame;
use betterlite_openai::text_completion_stream::without_nulls;
use betterlite_provider::provider::Provider;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk as ShapedChunk;
use betterlite_streaming::stream_chunk_shaping::usage_totals::calculate_total_usage;
use betterlite_streaming::streamed_response_assembly::cost::{
    CostError, CostInput, StreamLogging, stamp_usage_cost,
};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::{ChatResponse, Response};
use betterlite_streaming::streamed_response_assembly::{Request, stream_chunk_builder};
use betterlite_tokenizer::count::request::Message;
use rust_decimal::Decimal;

use super::end_of_stream::StreamEnd;
use crate::cost_service::deployment::{Bill, calculate};
use crate::state::ServerState;
use crate::stream_cleanup::ports::CleanupError;

// litellm.stream_chunk_builder(chunks, messages) over the chunks the relay handed the generator
pub(super) async fn assembled_chunks(
    chunks: &[JsonObject],
    messages: Option<&[Json]>,
    now: SystemTime,
) -> Result<Option<JsonObject>, CleanupError> {
    let records = chunks
        .iter()
        .map(|chunk| serde_json::to_value(chunk).and_then(serde_json::from_value::<Chunk>))
        .collect::<Result<Vec<Chunk>, serde_json::Error>>()
        .map_err(|error| CleanupError::Port(error.to_string()))?;
    let Some(response) = assemble(&records, messages, now).await? else {
        return Ok(None);
    };
    json_response(&response).map(Some)
}

async fn assemble(
    records: &[Chunk],
    messages: Option<&[Json]>,
    now: SystemTime,
) -> Result<Option<Response>, CleanupError> {
    let typed = typed_messages(messages);
    let counter = CollectedCounter::bundled().ok_or_else(|| {
        CleanupError::Port("the bundled token counter could not be loaded".to_owned())
    })?;
    let hooks = silent_hooks().map_err(|error| CleanupError::Port(error.to_string()))?;
    let seconds = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let request = Request {
        chunks: Some(records),
        messages: typed.as_deref(),
        count_prompt_tokens: None,
        logging: None,
        costs: &NoCosts,
        counter: &counter,
        metadata: None,
        now: i64::try_from(seconds).unwrap_or(i64::MAX),
    };
    stream_chunk_builder(&request, &hooks)
        .await
        .map_err(|error| CleanupError::Port(error.to_string()))
}

fn json_response(response: &Response) -> Result<JsonObject, CleanupError> {
    let mut body = serde_json::to_value(response)
        .and_then(serde_json::from_value::<JsonObject>)
        .map_err(|error| CleanupError::Port(error.to_string()))?;
    // the builder's hidden params leave the dump as LiteLLM's private _hidden_params
    if let Some(hidden) = body.shift_remove("hidden_params") {
        body.insert("_hidden_params".to_owned(), hidden);
    }
    Ok(body)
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

pub(crate) struct StreamBilling {
    pub(crate) pricing: Option<(Arc<ServerState>, usize, JsonObject)>,
    pub(crate) records: Vec<Chunk>,
}

impl StreamBilling {
    pub(crate) async fn finish(
        &mut self,
        end: &StreamEnd,
        hidden: &JsonObject,
        model: &str,
    ) -> Option<JsonObject> {
        let messages = end.request_data.get("messages").and_then(list);
        let Response::Chat(reply) = assemble(&self.records, messages, (end.logging.now)())
            .await
            .inspect_err(|error| tracing::warn!(%error, "could not assemble streamed chat usage"))
            .ok()??
        else {
            return None;
        };
        let mut usage: JsonObject =
            transcode(&without_nulls(serde_json::to_value(&reply.usage).ok()?)).ok()?;
        if let Some(amount) = self.cost(&reply, &usage, hidden).await {
            usage.insert("cost".to_owned(), decimal_json(amount));
        }
        // Reuse the provider envelope and the same empty choice projection as an upstream usage event.
        let mut last = self.records.pop()?;
        last.choices.clear();
        last.usage = None;
        last.hidden_params = None;
        last.service_tier = reply.service_tier;
        let envelope = without_nulls(serde_json::to_value(last).ok()?);
        let frame =
            ClientFrame::parse(&serde_json::to_vec(&envelope).ok()?, model, true).ok()??;
        let mut body: JsonObject = transcode(&frame).ok()?;
        body.insert("usage".to_owned(), Json::Object(usage));
        Some(body)
    }

    async fn cost(
        &self,
        reply: &ChatResponse,
        usage: &JsonObject,
        hidden: &JsonObject,
    ) -> Option<Decimal> {
        if let Some(reported) = reply.usage.cost {
            return Some(reported);
        }
        let (server, slot, params) = self.pricing.as_ref()?;
        let deployment = server.executor.deployments.get(*slot)?;
        let provider = Provider::slug(deployment);
        let bill = Bill {
            params,
            body: &transcode(reply).ok()?,
            call_type: CallType::Acompletion,
            provider: Some(provider),
            replay: false,
            view: ResponseView::Typed(TypedResponse {
                kind: ResponseKind::Chat,
                model: Some(&reply.model),
                usage: BillingUsage::Mapping(usage),
                service_tier: reply.service_tier.as_deref(),
                hidden_params: Some(hidden),
            }),
        };
        let amount = Box::pin(calculate(server, *slot, bill)).await?;
        let charge = Charge(provider, amount);
        let input = CostInput {
            model: &reply.model,
            usage: &reply.usage,
            hidden_params: &reply.hidden_params,
        };
        stamp_usage_cost(&input, Some(&charge)).ok()?
    }
}

// The builder's stamping port is synchronous, so await the shared calculator before invoking it.
pub(super) struct Charge<'call>(pub(super) &'call str, pub(super) Decimal);

impl StreamLogging for Charge<'_> {
    fn provider(&self) -> Option<&str> {
        Some(self.0)
    }

    fn response_cost(&self, _input: &CostInput<'_>) -> Result<Option<Decimal>, CostError> {
        Ok(Some(self.1))
    }
}
