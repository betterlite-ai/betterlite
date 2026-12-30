use std::mem;

use betterlite_http::{error::HttpError, proxy::limits::TransportLimits};
use betterlite_logging::fields::usage::{parse::usage_from_mapping, project::usage_json};
use betterlite_openai::stream::chunk::{Choice, Chunk, ChunkError, Delta};
use betterlite_openai::text_completion_stream::without_nulls;
use betterlite_redact::error::RedactionError;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::usage_totals::{
    calculate_total_usage, resolve_provider_reported_cost,
};
use betterlite_streaming::stream_usage_assembly::UsageAssemblyError::ServerToolUse;
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter;
use betterlite_streaming::stream_usage_assembly::wire::{Usage, UsageRecord as StreamTokens};
use betterlite_streaming::streamed_response_assembly::{
    AssemblyError, Request, response::Response, stream_chunk_builder,
};
use betterlite_tokenizer::count::request::Message;
use rust_decimal::Decimal;
use serde::{Serialize, de::Error as _};
use serde_json::Result as JsonResult;
use thiserror::Error;

use super::{Json, JsonObject, Projected, StreamRecord, nonempty};
use crate::bedrock_dispatch::frames::projection::{UsageMode, parse_body};
use crate::openai_dispatch::{Incoming, Report, ReportedCost, ReportedUsage};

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

pub struct Accumulator {
    assembly_model: String,
    wrapper_model: Option<String>,
    chunks: Option<Vec<StreamRecord>>,
    cost: Option<Decimal>,
    closing: Option<Chunk>,
    remaining: usize,
    messages: Option<Vec<Message>>,
    sent_first_chunk: bool,
    sent_last_chunk: bool,
    finish_reason: Option<String>,
}

impl Default for Accumulator {
    fn default() -> Self {
        let limit = TransportLimits::DEFAULT.body_bytes;
        Self::new(true, &None::<()>, None, limit, ("", None))
    }
}

impl Accumulator {
    #[must_use]
    pub fn new<M>(
        include_usage: bool,
        messages: &M,
        header: Option<Decimal>,
        limit: usize,
        (model, wrapper_model): (&str, Option<&str>),
    ) -> Self
    where
        M: Serialize,
    {
        let decoded = serde_json::to_value(messages).and_then(serde_json::from_value);
        Self {
            assembly_model: model.to_owned(),
            wrapper_model: wrapper_model.map(str::to_owned),
            messages: decoded.ok(),
            chunks: include_usage.then(Vec::new),
            cost: header.filter(|cost| *cost > Decimal::ZERO),
            closing: None,
            remaining: limit,
            sent_first_chunk: false,
            sent_last_chunk: false,
            finish_reason: None,
        }
    }

    pub fn push(
        &mut self,
        event: &[u8],
        alias: &str,
        mode: UsageMode,
    ) -> Result<(Option<JsonObject>, Option<JsonObject>), ChunkError> {
        let remaining = self.remaining.checked_sub(event.len());
        self.remaining = remaining
            .ok_or_else(|| serde_json::Error::custom("chat stream exceeded the body limit"))?;
        let incoming: Incoming<StreamTokens> = serde_json::from_slice(event)?;
        let Some(mut projected) = parse_body(incoming.body, &self.assembly_model, true)? else {
            return Ok((None, None));
        };
        let show = self.visible(&mut projected)?;
        if !show && incoming.usage.is_none() && self.sent_last_chunk {
            if let Some(closing) = &mut self.closing {
                closing.system_fingerprint = projected.chunk.system_fingerprint;
            }
            return Ok((None, None));
        }
        let mut body = projected.render(mode)?;
        let usage = incoming.usage.map(|report| self.record_usage(report));
        let rebuilt = usage.is_some();
        let model = &projected.chunk.model;
        let private = if rebuilt {
            Some(log_frame(event, show.then_some(&body), model)?)
        } else {
            show.then(|| body.clone())
        };
        if let Some(chunks) = &mut self.chunks {
            let record = serde_json::to_vec(&Report { body: &body, usage })?;
            chunks.push(serde_json::from_slice(&record)?);
        }
        let _discarded = projected.chunk.service_tier.take_if(|_| !show);
        if rebuilt && let Some(wrapper) = &self.wrapper_model {
            body.insert("model".to_owned(), Json::Text(wrapper.clone()));
        }
        self.keep_identity(projected.chunk, alias, &mut body);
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

    fn visible(&mut self, projected: &mut Projected) -> Result<bool, ChunkError> {
        let mut show = false;
        let choices = &mut projected.chunk.choices;
        for (position, (choice, extra)) in choices.iter_mut().zip(&projected.extensions).enumerate()
        {
            let reason = choice.finish_reason.take();
            if position == 0 && reason.is_some() {
                self.finish_reason = reason;
            }
            if self.sent_first_chunk {
                choice.delta.role = None;
            }
            let delta: JsonObject = serde_json::from_slice(&serde_json::to_vec(&choice.delta)?)?;
            show |= choice.logprobs.is_some() || delta.values().chain(extra.values()).any(nonempty);
        }
        if show || self.sent_last_chunk {
            self.sent_first_chunk |= show;
            return Ok(show);
        }
        // Usage-only reports have a synthetic choice but no corresponding extension map.
        if self.finish_reason.is_some()
            && !projected.extensions.is_empty()
            && let Some(first) = choices.first_mut()
        {
            first.delta = Delta::default();
            first.finish_reason.clone_from(&self.finish_reason);
            self.sent_last_chunk = true;
            return Ok(true);
        }
        Ok(false)
    }

    #[must_use]
    pub fn is_terminal_reset(&self, provider: &str, error: &HttpError) -> bool {
        matches!(provider, "openai" | "azure" | "azure_ai")
            && self.finish_reason.is_some()
            && matches!(error, HttpError::Request(_))
    }

    fn keep_identity(&mut self, mut chunk: Chunk, alias: &str, body: &mut JsonObject) {
        if !alias.is_empty() {
            alias.clone_into(&mut chunk.model);
            body.insert("model".to_owned(), Json::Text(chunk.model.clone()));
        }
        if let Some(previous) = self.closing.take() {
            chunk.service_tier = chunk.service_tier.or(previous.service_tier);
        }
        self.closing = Some(chunk);
    }

    pub fn refresh_retained_fingerprint(&self, retained: &mut [StreamRecord]) {
        if let Some(last) = retained.last_mut() {
            let closing = self.closing.as_ref();
            last.system_fingerprint = closing.and_then(|chunk| chunk.system_fingerprint.clone());
        }
    }

    // The generator logs the served model before stamping the synthesized stop and usage report.
    pub fn take_for_logging(&mut self) -> (Self, Option<String>) {
        let mut collected = mem::take(self);
        let wrapper = collected.wrapper_model.take();
        (collected, wrapper)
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
        body.model = finished.wrapper_model.take().unwrap_or(body.model);
        if !finished.sent_last_chunk {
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

fn log_frame(event: &[u8], visible: Option<&JsonObject>, model: &str) -> JsonResult<JsonObject> {
    let mut raw: JsonObject = serde_json::from_slice(event)?;
    if let Some(fields) = visible {
        raw.extend(fields.clone());
    } else {
        raw.shift_remove("service_tier");
        raw.insert("model".to_owned(), Json::Text(model.to_owned()));
    }
    Ok(raw)
}
