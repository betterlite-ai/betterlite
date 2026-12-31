use std::{iter::zip, mem};

use betterlite_bedrock::converse_events::wire::non_empty;
use betterlite_context::bedrock_model::strip_bedrock_routing_prefix;
use betterlite_http::{error::HttpError, proxy::limits::TransportLimits};
use betterlite_logging::fields::usage::{parse::usage_from_mapping, project::usage_json};
use betterlite_models::call_helpers::finish_reason::map_finish_reason;
use betterlite_openai::chat::deployment::Provider;
use betterlite_openai::stream::chunk::{Choice, Chunk, ChunkError, Delta};
use betterlite_redact::error::RedactionError;
use betterlite_streaming::stream_chunk_shaping::ChunkProgress;
use betterlite_streaming::stream_chunk_shaping::creation::{StreamInstant, system_instant};
use betterlite_streaming::stream_chunk_shaping::usage_totals::{
    calculate_total_usage, resolve_provider_reported_cost,
};
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter;
use betterlite_streaming::stream_usage_assembly::wire::{Usage, UsageRecord as StreamTokens};
use betterlite_streaming::streamed_response_assembly::AssemblyError;
use betterlite_tokenizer::count::request::Message;
use rust_decimal::Decimal;
use serde::{Serialize, de::Error as _};
use thiserror::Error;
use uuid::Uuid;

use self::closing::{fresh_chunk, usage_frame};
use super::{Json, JsonObject, Projected, StreamRecord, for_log};
use crate::bedrock_dispatch::frames::projection::{UsageMode, parse_body};
use crate::openai_dispatch::{Incoming, Report, ReportedCost, ReportedUsage};

mod closing;
mod tests;

#[derive(Debug, Error)]
pub enum ClosingError {
    #[error("invalid closing chunk")]
    Json(#[from] serde_json::Error),
    #[error("cannot initialize the assembly redactor")]
    Redaction(#[from] RedactionError),
    #[error("cannot assemble stream usage")]
    Assembly(#[from] AssemblyError),
}

type ClosingFrames = Result<Vec<JsonObject>, ClosingError>;

// LiteLLM's is_chunk_non_empty shows these fields once they are present, even when empty.
const PRESENT: [&str; 6] = [
    "annotations",
    "function_call",
    "provider_specific_fields",
    "reasoning_content",
    "reasoning_items",
    "tool_calls",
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
            self.finish_reason = Some(reason);
        }
        let opened = self.progress.sent_first_chunk;
        let closed = self.progress.sent_last_chunk;
        let role = first.delta.role.take();
        let mut found = role.is_some() && !opened;
        let (mut filled, mut scored, mut others) = (false, false, false);
        for (choice, extra) in zip(&mut projected.chunk.choices, &projected.extensions) {
            choice.finish_reason = None;
            let own = choice.delta.role.take();
            let delta: JsonObject = serde_json::from_slice(&serde_json::to_vec(&choice.delta)?)?;
            for (key, item) in delta.iter().chain(extra) {
                filled |= non_empty(item);
                found |= PRESENT.contains(&key.as_str());
            }
            scored |= choice.logprobs.is_some();
            others |= own.is_some();
            choice.delta.role = own;
        }
        found |= filled;
        let named = if found { !opened } else { role.is_some() };
        let assistant = (!opened).then(|| String::from("assistant"));
        if let Some(opening) = projected.chunk.choices.first_mut() {
            opening.delta.role = if found { assistant } else { role };
        }
        let pending = self.finish_reason.is_some();
        // Usage-only reports have a synthetic choice but no corresponding extension map.
        let terminal = !found && pending && !closed && !projected.extensions.is_empty();
        if let Some(received) = self.finish_reason.as_deref().filter(|_| terminal) {
            projected.chunk.choices.truncate(1);
            projected.extensions.clear();
            for choice in &mut projected.chunk.choices {
                (choice.index, choice.delta) = (0, Delta::default());
                choice.finish_reason = Some(map_finish_reason(received).reason.as_str().to_owned());
            }
            self.progress.sent_last_chunk = true;
        }
        let returned = found || terminal || (closed && reported) || (!pending && scored);
        self.progress.sent_first_chunk |= returned;
        // LiteLLM strips the usage and then skips a frame that has nothing else left to send.
        Ok(returned && (!reported || terminal || scored || filled || others || named))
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
        let Some(chunks) = finished.chunks.as_deref() else {
            return Ok(frames);
        };
        frames.push(usage_frame(&finished, chunks, body, counter).await?);
        Ok(frames)
    }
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
