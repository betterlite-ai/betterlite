use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_provider::provider::Provider;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk as ShapedChunk;
use betterlite_streaming::stream_chunk_shaping::usage_totals::calculate_total_usage;
use betterlite_streaming::streamed_response_assembly::cost::{
    CostError, CostInput, StreamLogging, stamp_usage_cost,
};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::{Request, stream_chunk_builder};
use betterlite_tokenizer::count::request::Message;
use rust_decimal::Decimal;

use crate::cost_service::deployment::{Bill, calculate, text};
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
    let typed = typed_messages(messages);
    let counter = CollectedCounter::bundled().ok_or_else(|| {
        CleanupError::Port("the bundled token counter could not be loaded".to_owned())
    })?;
    let hooks = silent_hooks().map_err(|error| CleanupError::Port(error.to_string()))?;
    let seconds = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let request = Request {
        chunks: Some(&records),
        messages: typed.as_deref(),
        count_prompt_tokens: None,
        logging: None,
        costs: &NoCosts,
        counter: &counter,
        metadata: None,
        now: i64::try_from(seconds).unwrap_or(i64::MAX),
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

pub(crate) struct StreamBilling {
    pub(crate) server: Arc<ServerState>,
    pub(crate) slot: usize,
    pub(crate) tier: Option<String>,
}

impl StreamBilling {
    pub(crate) async fn stamp(
        &mut self,
        body: &mut JsonObject,
        event: &[u8],
        params: &JsonObject,
        hidden: &JsonObject,
    ) {
        // Providers can send the served tier on a delta before the usage frame.
        if let Some(tier) = text(body.get("service_tier")).filter(|tier| !tier.is_empty()) {
            self.tier = Some(tier.to_owned());
        }
        if let Some(Json::Object(usage)) = body.get_mut("usage")
            && let Some(cost) = self.cost(event, usage, params, hidden).await
        {
            usage.insert("cost".to_owned(), cost);
        }
    }

    async fn cost(
        &self,
        event: &[u8],
        projected: &JsonObject,
        params: &JsonObject,
        hidden: &JsonObject,
    ) -> Option<Json> {
        // ChatUsage projects only token fields, so read the original cost and cache details before billing.
        let body: Json = serde_json::from_slice(event).ok()?;
        let Json::Object(fields) = &body else {
            return None;
        };
        let Json::Object(usage) = fields.get("usage")? else {
            return None;
        };
        if let Some(reported @ Json::Number(_)) = usage.get("cost") {
            return Some(reported.clone());
        }
        let deployment = self.server.executor.deployments.get(self.slot)?;
        let provider = Provider::slug(deployment);
        let model = text(fields.get("model"));
        let bill = Bill {
            params,
            body: &body,
            call_type: "acompletion",
            provider: Some(provider),
            replay: false,
            view: ResponseView::Typed(TypedResponse {
                kind: ResponseKind::ChatStream,
                model,
                usage: BillingUsage::Mapping(usage),
                service_tier: self.tier.as_deref(),
                hidden_params: Some(hidden),
            }),
        };
        let amount = Box::pin(calculate(&self.server, self.slot, &bill)).await?;
        let charge = Charge(provider, amount);
        let input = CostInput {
            model: model.unwrap_or(&deployment.litellm_model),
            usage: &transcode(projected).ok()?,
            hidden_params: &transcode(hidden).ok()?,
        };
        stamp_usage_cost(&input, Some(&charge))
            .ok()?
            .map(decimal_json)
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
