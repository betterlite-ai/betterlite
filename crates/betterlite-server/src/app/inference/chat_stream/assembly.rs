use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::recording::PortFailure;
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::request_params::merged_request;
use betterlite_openai::chat::{ChatRequest, deployment::ChatDeployment};
use betterlite_openai::stream::chunk::Chunk as ClientFrame;
use betterlite_openai::text_completion_stream::without_nulls;
use betterlite_provider::provider::Provider;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::records::JsonValue;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk as ShapedChunk;
use betterlite_streaming::stream_chunk_shaping::usage_totals::calculate_total_usage;
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter;
use betterlite_streaming::streamed_response_assembly::cost::{
    CostError, CostInput, StreamLogging, XAI_PROVIDER, stamp_usage_cost,
};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::{ChatResponse, Response};
use betterlite_streaming::streamed_response_assembly::{Request, stream_chunk_builder};
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::request::Message;
use rust_decimal::Decimal;

use super::snapshot::ChunkLog;
use crate::api::responses_routes::processing::{CostInputs, cost_request};
use crate::cost_service::deployment::calculate;
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::routes::chat::streaming::items::{UpstreamItems, relay, upstream_items};
use crate::sse_data_generator::types::StreamSnapshot as _;
use crate::sse_data_generator::types::{CleanupOutcome, ItemStream, StreamCleanup};
use crate::state::ServerState;
use crate::stream_cleanup::cleanup::DisconnectCleanup;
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
    json_response(assemble(&records, messages, now, None).await?)
}

async fn assemble(
    records: &[Chunk],
    messages: Option<&[Json]>,
    now: SystemTime,
    active: Option<&Counter>,
) -> Result<Option<Response>, CleanupError> {
    let typed = typed_messages(messages);
    let counter = CollectedCounter::bundled().ok_or_else(|| {
        CleanupError::Port("the bundled token counter could not be loaded".to_owned())
    })?;
    let selected = active.map(|configured| -> &dyn UsageTokenCounter { configured });
    let hooks = silent_hooks().map_err(|error| CleanupError::Port(error.to_string()))?;
    let seconds = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let request = Request {
        chunks: Some(records),
        messages: typed.as_deref(),
        count_prompt_tokens: None,
        logging: None,
        costs: &NoCosts,
        counter: selected.unwrap_or(&counter),
        metadata: None,
        now: i64::try_from(seconds).unwrap_or(i64::MAX),
    };
    stream_chunk_builder(&request, &hooks)
        .await
        .map_err(|error| CleanupError::Port(error.to_string()))
}

fn json_response(reply: Option<Response>) -> Result<Option<JsonObject>, CleanupError> {
    let Some(response) = reply else {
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

pub(crate) fn priced_items(
    source: UpstreamItems,
    deployment: &ChatDeployment,
    server: Arc<ServerState>,
    request: &ChatRequest,
    selected: Option<(usize, Arc<Counter>)>,
) -> (ItemStream, Option<Arc<StreamBilling>>) {
    let Some((slot, counter)) = selected else {
        return (upstream_items(source, deployment), None);
    };
    let params = transcode(&merged_request(deployment, request)).unwrap_or_else(|error| {
        tracing::warn!(%error, "cannot merge streamed chat billing options");
        source.end.request_data.clone()
    });
    let billing = Arc::new(StreamBilling {
        pricing: Some((server, slot, params, counter)),
        log: source.end.log.clone(),
        hidden: source.hidden.clone(),
        now: source.end.logging.now,
        records: Mutex::default(),
    });
    let items = relay(source, deployment, Arc::clone(&billing));
    (items, Some(billing))
}

pub(crate) struct StreamBilling {
    pub(crate) pricing: Option<(Arc<ServerState>, usize, JsonObject, Arc<Counter>)>,
    pub(crate) log: ChunkLog,
    pub(crate) hidden: JsonObject,
    pub(crate) now: fn() -> SystemTime,
    pub(crate) records: Mutex<Vec<Chunk>>,
}

pub(crate) struct PartialCharge(pub(crate) Decimal);
impl ResponseCostService for PartialCharge {
    fn completion_cost(&self, _request: &ResponseCostRequest<'_>) -> Result<Decimal, PortFailure> {
        Ok(self.0)
    }
}

impl StreamBilling {
    pub(crate) fn prepare(&self, first: &mut Chunk) -> Option<&Counter> {
        let (server, slot, _, counter) = self.pricing.as_ref()?;
        let provider = Provider::slug(server.executor.deployments.get(*slot)?);
        let key = "custom_llm_provider".to_owned();
        let name = JsonValue::String(provider.to_owned());
        if let Some(JsonValue::Object(hidden)) = &mut first.hidden_params {
            hidden.insert(key, name);
        } else {
            first.hidden_params = Some(JsonValue::Object(BTreeMap::from([(key, name)])));
        }
        Some(counter)
    }

    pub(crate) async fn finish(&self, model: &str) -> Option<(JsonObject, Decimal)> {
        let records = || self.records.lock().unwrap_or_else(PoisonError::into_inner);
        let mut chunks = records().clone();
        let messages = self.log.collected().messages;
        let counter = self.prepare(chunks.first_mut()?);
        let now = (self.now)();
        let assembled = match assemble(&chunks, messages.as_deref(), now, counter).await {
            Ok(reply) => reply,
            Err(error) => {
                tracing::warn!(%error, "assembling usage without streamed content");
                for record in &mut chunks {
                    record.choices.clear();
                }
                assemble(&chunks, None, now, counter).await.ok()?
            }
        };
        let Response::Chat(reply) = assembled? else {
            return None;
        };
        let mut usage: JsonObject =
            transcode(&without_nulls(serde_json::to_value(&reply.usage).ok()?)).ok()?;
        let price = self.cost(&reply, &usage).await;
        if let Some(amount) = reply.usage.cost.or(price) {
            usage.insert("cost".to_owned(), decimal_json(amount));
        }
        let mut last = chunks.pop()?;
        last.choices.clear();
        last.usage = None;
        last.hidden_params = None;
        last.service_tier = reply.service_tier;
        let envelope = without_nulls(serde_json::to_value(last).ok()?);
        let frame =
            ClientFrame::parse(&serde_json::to_vec(&envelope).ok()?, model, true).ok()??;
        let mut body: JsonObject = transcode(&frame).ok()?;
        body.insert("usage".to_owned(), Json::Object(usage));
        records().clear();
        Some((body, price.unwrap_or_default()))
    }

    async fn cost(&self, reply: &ChatResponse, usage: &JsonObject) -> Option<Decimal> {
        let (server, slot, params, _) = self.pricing.as_ref()?;
        let deployment = server.executor.deployments.get(*slot)?;
        let provider = Provider::slug(deployment);
        if reply.usage.cost.is_some() && provider != XAI_PROVIDER {
            return reply.usage.cost;
        }
        let view = ResponseView::Typed(TypedResponse {
            kind: ResponseKind::Chat,
            model: Some(&reply.model),
            usage: BillingUsage::Mapping(usage),
            service_tier: reply.service_tier.as_deref(),
            hidden_params: Some(&self.hidden),
        });
        let inputs = CostInputs::new(params.clone(), transcode(reply).ok()?, view);
        let empty = JsonObject::new();
        let kind = CallType::Acompletion;
        let mut bill = cost_request(deployment, &self.hidden, &inputs, &empty, kind);
        bill.custom_llm_provider = Some(provider);
        let amount = Box::pin(calculate(server, *slot, bill)).await?;
        if reply.usage.cost.is_some() {
            return Some(amount);
        }
        let input = CostInput {
            model: &reply.model,
            usage: &reply.usage,
            hidden_params: &reply.hidden_params,
        };
        stamp_usage_cost(&input, Some(&Charge(provider, amount))).ok()?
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

pub(super) struct BilledCleanup(
    pub(super) Arc<DisconnectCleanup<UserAPIKeyAuth>>,
    pub(super) Option<Arc<StreamBilling>>,
);
impl StreamCleanup<UserAPIKeyAuth> for BilledCleanup {
    fn finalize(&self, outcome: CleanupOutcome<UserAPIKeyAuth>) {
        let billing = self.1.as_ref().map(Arc::clone);
        let inner = Arc::clone(&self.0);
        let _cleanup = self.0.tracker.spawn(async move {
            if outcome.client_disconnected
                && let Some(active) = billing
                && let Some((body, _)) = active.finish("").await
            {
                let stream = &active.log.stream;
                let mut log = stream.lock().unwrap_or_else(PoisonError::into_inner);
                log.chunks.push(body);
            }
            inner.finalize(outcome);
        });
    }
}
