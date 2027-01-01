use std::{iter::zip, mem};

use betterlite_bedrock::converse_events::wire::non_empty;
use betterlite_context::bedrock_model::strip_bedrock_routing_prefix;
use betterlite_http::{error::HttpError, proxy::limits::TransportLimits};
use betterlite_logging::fields::usage::{parse::usage_from_mapping, project::usage_json};
use betterlite_openai::chat::deployment::Provider;
use betterlite_openai::stream::chunk::{Choice, Chunk, ChunkError, Delta};
use betterlite_streaming::stream_chunk_shaping::ChunkProgress;
use betterlite_streaming::stream_chunk_shaping::creation::{StreamInstant, system_instant};
use betterlite_streaming::stream_chunk_shaping::usage_totals::{
    calculate_total_usage, resolve_provider_reported_cost,
};
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter;
use betterlite_streaming::stream_usage_assembly::wire::{Usage, UsageRecord as StreamTokens};
use betterlite_tokenizer::count::request::Message;
use rust_decimal::Decimal;
use serde::{Serialize, de::Error as _};
use uuid::Uuid;

use self::closing::{ClosingError, fresh_chunk, prepare_media, single, usage_frame};
use super::{Json, JsonObject, Projected, StreamRecord, for_log};
use crate::bedrock_dispatch::frames::projection::{UsageMode, parse_body};
use crate::openai_dispatch::{Incoming, Report, ReportedCost, ReportedUsage};

pub mod closing;
mod tests;

type ClosingFrames = Result<Vec<JsonObject>, ClosingError>;

// LiteLLM's is_chunk_non_empty shows these fields once they are present, even when empty.
const PRESENT: [&str; 5] = [
    "annotations",
    "function_call",
    "provider_specific_fields",
    "reasoning_content",
    "reasoning_items",
];

pub struct Accumulator {
    wrapper: Option<(String, bool)>,
    chunks: Option<Vec<StreamRecord>>,
    cost: Option<Decimal>,
    closing: Option<Chunk>,
    remaining: usize,
    messages: Option<Vec<Message>>,
    progress: ChunkProgress,
    finish_reason: Option<String>,
    now: fn() -> StreamInstant,
    next_id: fn() -> Uuid,
}

impl Default for Accumulator {
    fn default() -> Self {
        let limit = TransportLimits::DEFAULT.body_bytes;
        Self::new(true, &None::<()>, None, limit, None)
    }
}

impl Accumulator {
    #[must_use]
    pub fn new<M>(
        include_usage: bool,
        messages: &M,
        header: Option<Decimal>,
        limit: usize,
        provider: Option<Provider>,
    ) -> Self
    where
        M: Serialize,
    {
        let decoded = serde_json::to_value(messages).and_then(serde_json::from_value);
        Self {
            wrapper: provider.map(|source| match source {
                Provider::OpenAi { model } => (model, false),
                Provider::Unsupported { model } => match model.split_once('/') {
                    Some(("bedrock", _)) => (strip_bedrock_routing_prefix(&model), false),
                    Some((slug, name)) => (name.to_owned(), matches!(slug, "azure" | "azure_ai")),
                    None => (model, false),
                },
            }),
            messages: decoded.ok(),
            chunks: include_usage.then(Vec::new),
            cost: header.filter(|cost| *cost > Decimal::ZERO),
            closing: None,
            remaining: limit,
            progress: ChunkProgress {
                sent_first_chunk: false,
                sent_last_chunk: false,
            },
            finish_reason: None,
            now: system_instant,
            next_id: Uuid::new_v4,
        }
    }

    #[must_use]
    pub fn with_clock(self, now: fn() -> StreamInstant, next_id: fn() -> Uuid) -> Self {
        Self {
            now,
            next_id,
            ..self
        }
    }

    // Azure changes the live model on provider chunks, but the wrapper caches its initial name.
    #[must_use]
    pub fn frame_model(&self, rebuilt: bool) -> Option<&str> {
        let (model, azure) = self.wrapper.as_ref()?;
        (rebuilt || !azure).then_some(model)
    }

    pub fn push(
        &mut self,
        event: &[u8],
        model: &str,
        mode: UsageMode,
    ) -> Result<(Option<JsonObject>, Option<JsonObject>), ChunkError> {
        let remaining = self.remaining.checked_sub(event.len());
        self.remaining = remaining
            .ok_or_else(|| serde_json::Error::custom("chat stream exceeded the body limit"))?;
        let incoming: Incoming<StreamTokens> = serde_json::from_slice(event)?;
        let ordinary = self.frame_model(false).unwrap_or(model);
        let Some(mut projected) = parse_body(incoming.body, ordinary, true)? else {
            return Ok((None, None));
        };
        let show = self.visible(&mut projected, incoming.usage.is_some())?;
        if !show && incoming.usage.is_none() && self.progress.sent_last_chunk {
            if let Some(closing) = &mut self.closing {
                closing.system_fingerprint = projected.chunk.system_fingerprint;
            }
            return Ok((None, None));
        }
        let mut body = projected.render(mode)?;
        let usage = incoming.usage.map(|report| self.record_usage(report));
        let rebuilt = usage.is_some();
        let model_name = &projected.chunk.model;
        let private = if rebuilt {
            Some(for_log(event, show.then_some(&body), model_name)?)
        } else {
            show.then(|| body.clone())
        };
        if let Some(chunks) = &mut self.chunks {
            let record = serde_json::to_vec(&Report { body: &body, usage })?;
            chunks.push(serde_json::from_slice(&record)?);
        }
        let _discarded = projected.chunk.service_tier.take_if(|_| !show);
        self.keep_identity(projected.chunk, &mut body, rebuilt);
        Ok((show.then_some(body), private))
    }

    fn record_usage(&mut self, report: ReportedUsage<StreamTokens>) -> StreamTokens {
        let price = match report.cost {
            Some(ReportedCost::Number(price)) => Some(price),
            Some(ReportedCost::Breakdown(cost)) => cost.total_cost,
            Some(ReportedCost::Text(_)) | None => None,
        };
        self.cost = price.or(self.cost);
        report.tokens
    }

    fn visible(&mut self, projected: &mut Projected, reported: bool) -> Result<bool, ChunkError> {
        let Some(first) = projected.chunk.choices.first_mut() else {
            return Ok(false);
        };
        if let Some(reason) = first.finish_reason.take() {
            // The projection already puts the MCP terminal's reason back on its frame, so it isn't pending.
            self.finish_reason = projected.identity.finish_reason.is_none().then_some(reason);
        }
        let opened = self.progress.sent_first_chunk;
        let closed = self.progress.sent_last_chunk;
        let media = prepare_media(self, &mut first.delta, &mut projected.extensions, reported);
        // OpenAI's tool-call branch names the assistant when the provider leaves the role out.
        let (special, scored) = (first.delta.tool_calls.is_some(), first.logprobs.is_some());
        let supplied = special.then(|| String::from("assistant"));
        let role = first.delta.role.take().or(supplied);
        let present = survey(projected)?;
        let pending = self.finish_reason.is_some();
        let found = present || (role.is_some() && !opened);
        let listed = !found && (media || (special && !closed));
        let shaped = found || listed || (scored && !pending);
        let assistant = (!opened).then(|| String::from("assistant"));
        if let Some(opening) = projected.chunk.choices.first_mut() {
            opening.delta.role = if shaped { assistant } else { role };
        }
        let fallback = !shaped && closed && reported;
        // Usage-only reports have a synthetic choice but no corresponding extension map.
        let terminal = !shaped && pending && !closed && !projected.extensions.is_empty();
        if listed || fallback || terminal {
            let received = self.finish_reason.as_deref().filter(|_| terminal);
            single(projected, received, fallback || media || !pending);
        }
        self.progress.sent_last_chunk |= terminal;
        let returned = shaped || fallback || terminal;
        self.progress.sent_first_chunk |= returned;
        let tier = projected.chunk.service_tier.as_deref();
        let tiered = tier.is_some_and(|given| !given.is_empty());
        Ok(returned && (!reported || terminal || tiered || meaningful(projected)?))
    }

    #[must_use]
    pub fn is_terminal_reset(&self, provider: &str, error: &HttpError) -> bool {
        matches!(provider, "openai" | "azure" | "azure_ai")
            && self.finish_reason.is_some()
            && matches!(error, HttpError::Request(_))
    }

    fn keep_identity(&mut self, mut chunk: Chunk, body: &mut JsonObject, rebuilt: bool) {
        let selected = self.frame_model(rebuilt);
        if let Some(name) = selected.filter(|name| *name != chunk.model) {
            body.insert("model".to_owned(), Json::Text(name.to_owned()));
        }
        let prior = self.closing.take().and_then(|last| last.service_tier);
        chunk.service_tier = chunk.service_tier.or(prior);
        self.closing = Some(chunk);
    }

    pub fn refresh_retained_fingerprint(&self, retained: &mut [StreamRecord]) {
        if let Some(last) = retained.last_mut() {
            let closing = self.closing.as_ref();
            last.system_fingerprint = closing.and_then(|chunk| chunk.system_fingerprint.clone());
        }
    }

    pub async fn finish(&mut self, counter: &dyn UsageTokenCounter) -> ClosingFrames {
        let mut finished = mem::take(self);
        let Some(mut body) = finished.closing.take().or_else(|| fresh_chunk(&finished)) else {
            return Ok(Vec::new());
        };
        let mut frames = Vec::new();
        // LiteLLM's end-of-stream terminal is a fresh response, and only its usage frame gets the served tier.
        let served = body.service_tier.take();
        if !finished.progress.sent_last_chunk {
            let pending = finished.finish_reason.take();
            body.choices = vec![Choice {
                index: 0,
                delta: Delta::default(),
                finish_reason: Some(pending.unwrap_or_else(|| String::from("stop"))),
                logprobs: None,
            }];
            frames.push(serde_json::from_slice(&serde_json::to_vec(&body)?)?);
        }
        body.service_tier = served;
        let Some(chunks) = finished.chunks.as_deref() else {
            return Ok(frames);
        };
        frames.push(usage_frame(&finished, chunks, body, counter).await?);
        Ok(frames)
    }
}

// Later choices count too, since dropping the frame would lose their output.
fn survey(projected: &mut Projected) -> Result<bool, ChunkError> {
    let mut present = false;
    let pairs = zip(&mut projected.chunk.choices, &projected.extensions);
    for (position, (choice, extra)) in pairs.enumerate() {
        choice.finish_reason = None;
        let delta: JsonObject = serde_json::from_slice(&serde_json::to_vec(&choice.delta)?)?;
        let mut fields = delta.iter().chain(extra);
        present |= fields.any(|(key, item)| closing::ordinary_field(position, key, item));
        present |= position != 0 && choice.logprobs.is_some();
    }
    Ok(present)
}

// LiteLLM's is_model_response_stream_empty, read once the usage is stripped.
fn meaningful(projected: &Projected) -> Result<bool, ChunkError> {
    let mut kept = false;
    for (choice, extra) in zip(&projected.chunk.choices, &projected.extensions) {
        let delta: JsonObject = serde_json::from_slice(&serde_json::to_vec(&choice.delta)?)?;
        let placed = choice.index != 0 || choice.logprobs.is_some();
        kept |= placed || delta.values().chain(extra.values()).any(non_empty);
    }
    Ok(kept)
}

pub fn reported_totals(chunks: &[StreamRecord]) -> serde_json::Result<Usage> {
    let reports: Vec<_> = chunks
        .iter()
        .filter_map(|record| {
            let raw = serde_json::to_vec(record.usage.as_ref()?).ok()?;
            let decoded: ReportedUsage<JsonObject> = serde_json::from_slice(&raw).ok()?;
            let normalized = usage_from_mapping(&decoded.tokens).ok()?;
            let usage = ReportedUsage {
                cost: decoded.cost,
                tokens: usage_json(&normalized),
            };
            let report = Report { body: (), usage };
            serde_json::from_slice(&serde_json::to_vec(&report).ok()?).ok()
        })
        .collect();
    let mut total = calculate_total_usage(&reports);
    total.cost = None;
    let mut usage: Usage = serde_json::from_value(serde_json::to_value(total)?)?;
    usage.cost = reports
        .iter()
        .rev()
        .find_map(|record| resolve_provider_reported_cost(record.usage.as_ref()?.cost.as_ref()?));
    Ok(usage)
}
