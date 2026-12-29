use std::mem;

use betterlite_http::{error::HttpError, proxy::limits::TransportLimits};
use betterlite_openai::{
    chat::deployment::{ChatDeployment, Provider},
    stream::chunk::{Choice, Chunk, ChunkError, Delta},
    text_completion_stream::without_nulls,
};
use betterlite_redact::error::RedactionError;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::{
    ChunkProgress,
    records::{JsonValue, StreamChunk},
    usage_totals::{calculate_total_usage, resolve_provider_reported_cost},
};
use betterlite_streaming::stream_usage_assembly::{
    UsageTokenCounter,
    wire::{Usage, UsageRecord as StreamTokens},
};
use betterlite_streaming::streamed_response_assembly::{
    AssemblyError, Request, response::Response, stream_chunk_builder,
};
use betterlite_tokenizer::count::request::Message;
use rust_decimal::Decimal;
use serde::{Serialize, de::Error as _};
use thiserror::Error;

use super::{Incoming, Json, JsonObject, Report, StreamRecord};
use crate::bedrock_dispatch::frames::projection::{UsageMode, delta_fields, parse_body};
use crate::openai_dispatch::ReportedCost;

#[derive(Debug, Error)]
pub enum ClosingError {
    #[error("invalid closing chunk")]
    Json(#[from] serde_json::Error),
    #[error("cannot initialize the assembly redactor")]
    Redaction(#[from] RedactionError),
    #[error("cannot assemble stream usage")]
    Assembly(#[from] AssemblyError),
    #[error("no assembled chat response")]
    Missing,
}

pub struct Accumulator {
    assembly_model: String,
    chunks: Vec<StreamRecord>,
    cost: Option<Decimal>,
    closing: Option<Chunk>,
    remaining: usize,
    messages: Option<Vec<Message>>,
    progress: ChunkProgress,
    finish_reason: Option<String>,
    omit_usage: bool,
}

impl Default for Accumulator {
    fn default() -> Self {
        Self::new(true, &None::<()>, None, TransportLimits::DEFAULT.body_bytes)
    }
}

impl Accumulator {
    #[must_use]
    pub fn new<M>(include_usage: bool, messages: &M, header: Option<Decimal>, limit: usize) -> Self
    where
        M: Serialize,
    {
        let decoded = serde_json::to_value(messages).and_then(serde_json::from_value);
        Self {
            assembly_model: String::new(),
            omit_usage: !include_usage,
            messages: decoded.ok(),
            chunks: Vec::new(),
            cost: header.filter(|cost| *cost > Decimal::ZERO),
            closing: None,
            remaining: limit,
            progress: ChunkProgress {
                sent_first_chunk: false,
                sent_last_chunk: false,
            },
            finish_reason: None,
        }
    }

    #[must_use]
    pub fn with_deployment(mut self, deployment: &ChatDeployment) -> Self {
        self.assembly_model = match &deployment.provider {
            Provider::OpenAi { model } => model.clone(),
            Provider::Unsupported { model } => match model.split_once('/') {
                Some(("azure" | "azure_ai", _)) => String::new(),
                Some((_, name)) => name.to_owned(),
                None => model.clone(),
            },
        };
        self
    }

    pub fn push(
        &mut self,
        event: &[u8],
        alias: &str,
        mode: UsageMode,
    ) -> Result<(Option<JsonObject>, Option<JsonObject>), ChunkError> {
        let Some(left) = self.remaining.checked_sub(event.len()) else {
            let error = serde_json::Error::custom("chat stream exceeded the body limit");
            return Err(ChunkError::from(error));
        };
        self.remaining = left;
        let incoming: Incoming<StreamTokens> = serde_json::from_slice(event)?;
        let fingerprint = incoming.body.contains_key("system_fingerprint");
        let Some(mut projected) = parse_body(incoming.body, &self.assembly_model, true)? else {
            return Ok((None, None));
        };
        let show = self.visible(&mut projected)?;
        if !show && incoming.usage.is_none() && self.progress.sent_last_chunk {
            return Ok((None, None));
        }
        let mut body = projected.render(mode)?;
        let mut private = show.then(|| body.clone());
        if let Some(report) = &incoming.usage {
            let mut original: JsonObject = serde_json::from_slice(event)?;
            if let Some(fields) = private {
                original.extend(fields);
            } else {
                original.shift_remove("service_tier");
                if !self.assembly_model.is_empty() {
                    original.insert("model".to_owned(), Json::Text(self.assembly_model.clone()));
                }
            }
            private = Some(original);
            if let Some(ReportedCost::Number(price)) = report.cost {
                self.cost = Some(price);
            }
        }
        let usage = incoming.usage.map(|report| report.tokens);
        // Projection supplies the empty arguments string for a name-only function delta.
        let record = serde_json::to_vec(&Report { body: &body, usage })?;
        self.chunks.push(serde_json::from_slice(&record)?);
        if !show {
            projected.chunk.service_tier = None;
        }
        self.keep_identity(projected.chunk, alias, &mut body, fingerprint);
        if let Some(record) = &mut private
            && let Some(value) = self
                .closing
                .as_ref()
                .and_then(|chunk| chunk.system_fingerprint.clone())
        {
            record.insert("system_fingerprint".to_owned(), Json::Text(value));
        }
        Ok((show.then_some(body), private))
    }

    fn visible(&mut self, projected: &mut Projected) -> Result<bool, ChunkError> {
        let mut show = false;
        let choices = &mut projected.chunk.choices;
        let deltas = choices.iter_mut().zip(&projected.extensions);
        for (position, (choice, extra)) in deltas.enumerate() {
            let reason = choice.finish_reason.take();
            if position == 0 && reason.is_some() {
                self.finish_reason = reason;
            }
            if self.progress.sent_first_chunk {
                choice.delta.role = None;
            }
            let delta: JsonObject = serde_json::from_slice(&serde_json::to_vec(&choice.delta)?)?;
            show |= choice.logprobs.is_some() || delta.values().chain(extra.values()).any(nonempty);
        }
        if show {
            self.progress.sent_first_chunk = true;
        } else if !self.progress.sent_last_chunk
            && self.finish_reason.is_some()
            // Usage-only reports have a synthetic choice but no corresponding extension map.
            && !projected.extensions.is_empty()
            && let Some(first) = choices.first_mut()
        {
            first.delta = Delta::default();
            first.finish_reason.clone_from(&self.finish_reason);
            self.progress.sent_last_chunk = true;
            return Ok(true);
        }
        Ok(show)
    }

    #[must_use]
    pub fn is_terminal_reset(&self, provider: &str, error: &HttpError) -> bool {
        matches!(provider, "openai" | "azure" | "azure_ai")
            && self.finish_reason.is_some()
            && matches!(error, HttpError::Request(_))
    }

    fn keep_identity(
        &mut self,
        mut chunk: Chunk,
        alias: &str,
        body: &mut JsonObject,
        fingerprint: bool,
    ) {
        if !alias.is_empty() {
            alias.clone_into(&mut chunk.model);
            body.insert("model".to_owned(), Json::Text(chunk.model.clone()));
        }
        let previous = self.closing.take();
        if !fingerprint {
            chunk.system_fingerprint = previous
                .as_ref()
                .and_then(|last| last.system_fingerprint.clone());
        }
        chunk.service_tier = chunk
            .service_tier
            .or_else(|| previous.and_then(|last| last.service_tier));
        self.closing = Some(chunk);
    }

    pub async fn finish(
        &mut self,
        counter: &dyn UsageTokenCounter,
    ) -> Result<Vec<JsonObject>, ClosingError> {
        let mut finished = mem::take(self);
        let mut frames = Vec::new();
        let Some(mut body) = finished.closing.take() else {
            return Ok(frames);
        };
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
        if finished.omit_usage {
            return Ok(frames);
        }
        body.choices = vec![empty(None)];
        let mut counted = match finished.assemble(counter, body.created).await {
            Ok(usage) => usage,
            Err(error @ ClosingError::Assembly(AssemblyError::Usage(_))) => return Err(error),
            Err(error) => {
                tracing::warn!(%error, "using reported totals after stream assembly failed");
                reported_totals(&finished.chunks)?
            }
        };
        counted.cost = finished.cost;
        let usage = without_nulls(serde_json::to_value(counted)?);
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
            chunks: Some(&self.chunks),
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
            return Err(ClosingError::Missing);
        };
        Ok(chat.usage)
    }
}

pub fn reported_totals(chunks: &[StreamRecord]) -> serde_json::Result<Usage> {
    let reports: Vec<_> = chunks
        .iter()
        .filter_map(|record| record.usage.clone())
        .filter_map(|report| serde_json::from_value(report).ok())
        .map(|report| StreamChunk {
            usage: Some(report),
            ..StreamChunk::default()
        })
        .collect();
    let mut total = calculate_total_usage(&reports);
    total.cost = None;
    let mut usage: Usage = serde_json::from_value(serde_json::to_value(total)?)?;
    usage.cost = reports
        .iter()
        .rev()
        .filter_map(|record| record.usage.as_ref()?.cost.as_ref())
        .filter(|cost| matches!(cost, JsonValue::Number(_)))
        .find_map(resolve_provider_reported_cost);
    Ok(usage)
}
pub(crate) struct Projected {
    pub(crate) chunk: Chunk,
    pub(crate) extensions: Vec<JsonObject>,
}

impl Projected {
    pub(crate) fn render(&mut self, mode: UsageMode) -> Result<JsonObject, ChunkError> {
        let mut reply: JsonObject = serde_json::from_slice(&serde_json::to_vec(&self.chunk)?)?;
        let Some(Json::List(choices)) = reply.get_mut("choices") else {
            return Ok(reply);
        };
        let mut metadata = JsonObject::new();
        let deltas = choices.iter_mut().filter_map(delta_fields);
        for (delta, mut extension) in deltas.zip(self.extensions.drain(..)) {
            let provider = "provider_specific_fields";
            if matches!(mode, UsageMode::Grafted)
                && let Some(Json::Object(fields)) = extension.get_mut(provider)
            {
                if fields.contains_key("trace") {
                    metadata.extend(fields.clone());
                    fields.shift_remove("trace");
                }
                extension.retain(|key, value| key != provider || nonempty(value));
            }
            delta.extend(extension);
        }
        if let Some(trace) = metadata.get("trace") {
            reply.insert(String::from("trace"), trace.clone());
            reply.insert(
                String::from("provider_specific_fields"),
                Json::Object(metadata),
            );
        }
        Ok(reply)
    }
}

pub(crate) fn extensions_of(delta: &mut JsonObject) -> JsonObject {
    let keys = [
        "provider_specific_fields",
        "annotations",
        "images",
        "audio",
        "reasoning_items",
    ];
    keys.into_iter()
        .filter_map(|key| delta.shift_remove_entry(key))
        .filter(|(_, value)| !matches!(value, Json::Null))
        .collect()
}

fn nonempty(value: &Json) -> bool {
    match value {
        Json::Object(fields) => !fields.is_empty(),
        Json::List(items) => !items.is_empty(),
        Json::Text(text) => !text.is_empty(),
        Json::Null | Json::Number(_) | Json::Bool(_) => false,
    }
}
