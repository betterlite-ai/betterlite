use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::recording::PortFailure;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::request_params::merged_request;
use betterlite_openai::chat::{ChatRequest, deployment::ChatDeployment};
use betterlite_openai::stream::chunk::Chunk as ClientFrame;
use betterlite_openai::text_completion_stream::without_nulls;
use betterlite_provider::{provider::Provider, stream_frames::reported_usage::reported_totals};
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::provider_chunk_decode::wrapper::is_stripped_chunk_empty;
use betterlite_streaming::stream_chunk_shaping::records::JsonValue;
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter;
use betterlite_streaming::streamed_response_assembly::cost::{StreamLogging, XAI_PROVIDER};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::{ChatResponse, Response};
use betterlite_streaming::streamed_response_assembly::{Request, stream_chunk_builder};
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::request::Message;
use rust_decimal::Decimal;

use super::logging::finish_billing;
use super::{logging::ChatRequestLogging, snapshot::ChunkLog};
use crate::cost_service::deployment::CUSTOM_LLM_PROVIDER;
use crate::cost_service::stream_billing::{Charge, cost, record_charge};
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::routes::chat::streaming::items::{UpstreamItems, upstream_items};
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
    counter: Option<&Counter>,
) -> Result<Option<JsonObject>, CleanupError> {
    let records = chunks
        .iter()
        .map(|chunk| serde_json::to_value(chunk).and_then(serde_json::from_value::<Chunk>))
        .collect::<Result<Vec<Chunk>, serde_json::Error>>()
        .map_err(|error| CleanupError::Port(error.to_string()))?;
    let xai: &dyn StreamLogging = &Charge(XAI_PROVIDER, Decimal::ZERO);
    let hidden = records.last().and_then(Chunk::hidden_object);
    let logging = hidden
        .and_then(|fields| fields.get(CUSTOM_LLM_PROVIDER))
        .is_some_and(|provider| provider.as_str() == Some(XAI_PROVIDER))
        .then_some(xai);
    json_response(assemble(&records, messages, now, counter, logging).await?)
}

async fn assemble(
    records: &[Chunk],
    messages: Option<&[Json]>,
    now: SystemTime,
    active: Option<&Counter>,
    logging: Option<&dyn StreamLogging>,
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
        logging,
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
    let records: Vec<Chunk> = chunks
        .iter()
        .filter_map(|chunk| transcode(chunk).ok())
        .collect();
    let usage = reported_totals(&records)
        .and_then(serde_json::to_value)
        .and_then(serde_json::from_value::<Json>)
        .unwrap_or(Json::Null);
    JsonObject::from([("usage".to_owned(), usage)])
}

pub(crate) fn priced_items(
    source: UpstreamItems,
    deployment: &ChatDeployment,
    server: Arc<ServerState>,
    request: &ChatRequest,
    selected: Option<(usize, Arc<Counter>, SystemTime)>,
) -> (ItemStream, Option<Arc<StreamBilling>>) {
    let Some((slot, counter, started)) = selected else {
        return (upstream_items(source, deployment), None);
    };
    let params = transcode(&merged_request(deployment, request)).unwrap_or_else(|error| {
        tracing::warn!(%error, "cannot merge streamed chat billing options");
        source.end.request_data.clone()
    });
    let mut billing = StreamBilling::from(&source);
    let provider = Json::Text(Provider::slug(deployment).to_owned());
    let provider_field = CUSTOM_LLM_PROVIDER.to_owned();
    billing.hidden.insert(provider_field, provider);
    billing.pricing = Some((server, slot, params, counter));
    billing.started = started;
    let active = Arc::new(billing);
    let items = upstream_items((source, Arc::clone(&active)), deployment);
    (items, Some(active))
}

pub(crate) struct StreamBilling {
    pub(crate) pricing: Option<(Arc<ServerState>, usize, JsonObject, Arc<Counter>)>,
    pub(crate) log: ChunkLog,
    pub(crate) hidden: JsonObject,
    pub(crate) logging: Arc<ChatRequestLogging>,
    pub(crate) started: SystemTime,
    pub(crate) records: Mutex<Vec<Chunk>>,
}
impl From<&UpstreamItems> for StreamBilling {
    fn from(source: &UpstreamItems) -> Self {
        Self {
            pricing: None,
            log: source.end.log.clone(),
            hidden: source.hidden.clone(),
            logging: Arc::clone(&source.end.logging),
            started: UNIX_EPOCH,
            records: Mutex::default(),
        }
    }
}

pub(crate) struct PartialCharge(pub(crate) Decimal);
impl ResponseCostService for PartialCharge {
    fn completion_cost(&self, _request: &ResponseCostRequest<'_>) -> Result<Decimal, PortFailure> {
        Ok(self.0)
    }
}

impl StreamBilling {
    pub(crate) fn retain(&self, event: &[u8]) -> serde_json::Result<bool> {
        let mut chunk: Chunk = serde_json::from_slice(event)?;
        let billing_only = chunk.choices.is_empty()
            || chunk.usage.is_some()
                && serde_json::from_slice(event)
                    .is_ok_and(|record| is_stripped_chunk_empty(&record));
        let mut records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
        let provider = text(&self.hidden, CUSTOM_LLM_PROVIDER).filter(|_| records.is_empty());
        if let Some(name) = provider {
            let mut hidden = chunk.hidden_object().cloned().unwrap_or_default();
            let origin = JsonValue::String(name.to_owned());
            hidden.insert(CUSTOM_LLM_PROVIDER.to_owned(), origin);
            chunk.hidden_params = Some(JsonValue::Object(hidden));
        }
        records.push(chunk);
        Ok(billing_only)
    }

    pub(super) async fn bill(&self) -> Option<(JsonObject, Decimal)> {
        let records = || self.records.lock().unwrap_or_else(PoisonError::into_inner);
        let mut chunks = records().clone();
        let messages = self.log.collected().messages;
        let counter = self.pricing.as_ref().map(|(.., active)| active.as_ref());
        let provider = text(&self.hidden, CUSTOM_LLM_PROVIDER);
        let now = (self.logging.now)();
        let last = chunks.last()?;
        let reply = match assemble(&chunks, messages.as_deref(), now, counter, None).await {
            Ok(Some(Response::Chat(mut reply))) => {
                reply.service_tier = chunks
                    .iter()
                    .rev()
                    .find_map(|record| record.service_tier.clone());
                *reply
            }
            Ok(Some(Response::Text(_)) | None) => return None,
            Err(error) => fallback_reply(&chunks, last, &error)?,
        };
        let mut usage: JsonObject =
            transcode(&without_nulls(serde_json::to_value(&reply.usage).ok()?)).ok()?;
        let charge = cost(self, &reply, &usage, now).await;
        if let Some(amount) = reply
            .usage
            .cost
            .or_else(|| Charge(provider?, charge.as_ref()?.amount).for_usage(&reply))
        {
            usage.insert("cost".to_owned(), decimal_json(amount));
        }
        let mut body = closing_usage(chunks.pop()?, reply, usage)?;
        records().clear();
        let spend = record_charge(&self.logging, charge.as_ref());
        if provider == Some(XAI_PROVIDER) {
            let provider_key = CUSTOM_LLM_PROVIDER.to_owned();
            let hidden = JsonObject::from([(provider_key, Json::Text(XAI_PROVIDER.to_owned()))]);
            body.insert("_hidden_params".to_owned(), Json::Object(hidden));
        }
        Some((body, spend))
    }
}

fn fallback_reply(chunks: &[Chunk], last: &Chunk, error: &CleanupError) -> Option<ChatResponse> {
    tracing::warn!(%error, "using reported totals after stream assembly failed");
    Some(ChatResponse {
        id: last.id.clone()?,
        object: "chat.completion".to_owned(),
        created: last.created?,
        model: last.model.clone()?,
        system_fingerprint: None,
        service_tier: None,
        choices: Vec::new(),
        usage: reported_totals(chunks).ok()?,
        hidden_params: last.hidden_object().cloned().unwrap_or_default(),
    })
}

fn closing_usage(mut last: Chunk, reply: ChatResponse, usage: JsonObject) -> Option<JsonObject> {
    last.id.get_or_insert(reply.id);
    last.model.get_or_insert(reply.model);
    last.object = Some("chat.completion.chunk".to_owned());
    last.created = Some(reply.created);
    last.service_tier = reply.service_tier;
    last.choices.clear();
    last.usage = None;
    last.hidden_params = None;
    let envelope = without_nulls(serde_json::to_value(last).ok()?);
    let frame = ClientFrame::parse(&serde_json::to_vec(&envelope).ok()?, "", true).ok()??;
    let mut body: JsonObject = transcode(&frame).ok()?;
    body.insert("usage".to_owned(), Json::Object(usage));
    Some(body)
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
                && let Some((body, _)) = finish_billing(&active).await
            {
                let stream = &active.log.stream;
                let mut log = stream.lock().unwrap_or_else(PoisonError::into_inner);
                log.chunks.push(body);
            }
            inner.finalize(outcome);
        });
    }
}
