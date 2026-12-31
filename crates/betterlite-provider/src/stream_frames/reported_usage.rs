use std::{iter::zip, mem};

use betterlite_bedrock::converse_events::wire::non_empty;
use betterlite_context::bedrock_model::strip_bedrock_routing_prefix;
use betterlite_http::{error::HttpError, proxy::limits::TransportLimits};
use betterlite_logging::fields::usage::{parse::usage_from_mapping, project::usage_json};
use betterlite_models::call_helpers::finish_reason::map_finish_reason;
use betterlite_openai::stream::chunk::{Choice, Chunk, ChunkError, Delta};
use betterlite_openai::{chat::deployment::Provider, text_completion_stream::without_nulls};
use betterlite_redact::error::RedactionError;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::usage_totals::{
    calculate_total_usage, resolve_provider_reported_cost,
};
use betterlite_streaming::stream_chunk_shaping::{ChunkProgress, creation::system_instant};
use betterlite_streaming::stream_usage_assembly::UsageAssemblyError::ServerToolUse;
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter;
use betterlite_streaming::stream_usage_assembly::wire::{Usage, UsageRecord as StreamTokens};
use betterlite_streaming::streamed_response_assembly::{
    AssemblyError, Request, response::Response, stream_chunk_builder,
};
use betterlite_tokenizer::count::request::Message;
use rust_decimal::Decimal;
use serde::{Serialize, de::Error as _};
use thiserror::Error;
use uuid::Uuid;

use super::{Json, JsonObject, Projected, StreamRecord, for_log};
use crate::bedrock_dispatch::frames::projection::{UsageMode, parse_body};
use crate::openai_dispatch::{Incoming, Report, ReportedCost, ReportedUsage};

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
const PRESENT: [&str; 3] = ["annotations", "reasoning_content", "reasoning_items"];

pub struct Accumulator {
    wrapper: Option<(String, bool)>,
    chunks: Option<Vec<StreamRecord>>,
    cost: Option<Decimal>,
    closing: Option<Chunk>,
    remaining: usize,
    messages: Option<Vec<Message>>,
    progress: ChunkProgress,
    finish_reason: Option<String>,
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
        let wrapper = provider.map(|source| match source {
            Provider::OpenAi { model } => (model, false),
            Provider::Unsupported { model } => match model.split_once('/') {
                Some(("bedrock", _)) => (strip_bedrock_routing_prefix(&model), false),
                Some((slug, name)) => (name.to_owned(), matches!(slug, "azure" | "azure_ai")),
                None => (model, false),
            },
        });
        Self {
            // A stream that ends before any provider chunk still closes, with a fresh id and time.
            closing: wrapper.as_ref().map(|(model, _)| Chunk {
                id: format!("chatcmpl-{}", Uuid::new_v4()),
                object: String::from("chat.completion.chunk"),
                created: u64::try_from(system_instant().seconds).unwrap_or_default(),
                model: model.clone(),
                choices: Vec::new(),
                usage: None,
                system_fingerprint: None,
                service_tier: None,
            }),
            wrapper,
            messages: decoded.ok(),
            chunks: include_usage.then(Vec::new),
            cost: header.filter(|cost| *cost > Decimal::ZERO),
            remaining: limit,
            progress: ChunkProgress {
                sent_first_chunk: false,
                sent_last_chunk: false,
            },
            finish_reason: None,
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
        let role = first.delta.role.take();
        let mut show = role.is_some() && (!opened || (reported && self.progress.sent_last_chunk));
        let assistant = (!opened).then(|| String::from("assistant"));
        first.delta.role = assistant.or_else(|| role.filter(|_| show));
        for (choice, extra) in zip(&mut projected.chunk.choices, &projected.extensions) {
            choice.finish_reason = None;
            let own = choice.delta.role.take();
            let delta: JsonObject = serde_json::from_slice(&serde_json::to_vec(&choice.delta)?)?;
            let mut all = delta.iter().chain(extra);
            let scored = choice.logprobs.is_some() && self.finish_reason.is_none();
            show |= scored || all.any(|(key, item)| non_empty(item) || PRESENT.contains(&&**key));
            choice.delta.role = own;
        }
        // Usage-only reports have a synthetic choice but no corresponding extension map.
        let terminal = !show && !self.progress.sent_last_chunk && !projected.extensions.is_empty();
        if let Some(received) = self.finish_reason.as_deref().filter(|_| terminal) {
            projected.chunk.choices.truncate(1);
            projected.extensions.clear();
            for choice in &mut projected.chunk.choices {
                (choice.index, choice.delta) = (0, Delta::default());
                choice.finish_reason = Some(map_finish_reason(received).reason.as_str().to_owned());
            }
            self.progress.sent_last_chunk = true;
            show = true;
        }
        self.progress.sent_first_chunk |= show;
        Ok(show)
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
        let Some(mut body) = finished.closing.take() else {
            return Ok(Vec::new());
        };
        let mut frames = Vec::new();
        let empty = |finish_reason| Choice {
            index: 0,
            delta: Delta::default(),
            finish_reason,
            logprobs: None,
        };
        if !finished.progress.sent_last_chunk {
            let pending = finished.finish_reason.take();
            body.choices = vec![empty(Some(pending.unwrap_or_else(|| String::from("stop"))))];
            frames.push(serde_json::from_slice(&serde_json::to_vec(&body)?)?);
        }
        let Some(chunks) = finished.chunks.as_deref() else {
            return Ok(frames);
        };
        body.choices = vec![empty(None)];
        let mut assembled = match finished.assemble(counter, body.created).await {
            Ok(usage) => usage,
            Err(error @ ClosingError::Assembly(AssemblyError::Usage(ServerToolUse { .. }))) => {
                return Err(error);
            }
            Err(error) => {
                tracing::warn!(%error, "using reported totals after stream assembly failed");
                body.service_tier = None;
                reported_totals(chunks)?
            }
        };
        assembled.cost = finished.cost;
        let usage = without_nulls(serde_json::to_value(assembled)?);
        let report = Report { body, usage };
        frames.push(serde_json::from_slice(&serde_json::to_vec(&report)?)?);
        Ok(frames)
    }

    async fn assemble(
        &self,
        counter: &dyn UsageTokenCounter,
        created: u64,
    ) -> Result<Usage, ClosingError> {
        let request = Request {
            chunks: self.chunks.as_deref(),
            messages: self.messages.as_deref(),
            logging: None,
            costs: &NoCosts,
            counter,
            count_prompt_tokens: None,
            metadata: None,
            now: i64::try_from(created).unwrap_or(i64::MAX),
        };
        let hooks = silent_hooks()?;
        let Some(Response::Chat(chat)) = stream_chunk_builder(&request, &hooks).await? else {
            return Err(ClosingError::from(AssemblyError::MissingChoice));
        };
        Ok(chat.usage)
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
