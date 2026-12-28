use std::mem;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::stream::chunk::{Choice, Chunk, ChunkError, Delta};
use betterlite_openai::text_completion_stream::without_nulls;
use betterlite_streaming::collected_assembly::{counter::CollectedCounter, silent::silent_hooks};
use betterlite_streaming::stream_usage_assembly::{
    UsageRequest, calculate_usage,
    wire::{self, UsageRecord as StreamTokens, UsageSlot},
};
use betterlite_streaming::streamed_response_assembly::records::Chunk as StreamRecord;
use betterlite_tokenizer::count::request::Message;
use futures_util::FutureExt as _;
use rust_decimal::Decimal;
use serde::de::Error as _;
use serde::{Deserialize, Serialize};

use super::StreamUsageState;
use crate::bedrock_dispatch::frames::projection::{UsageMode, delta_fields, parse_body};
use crate::openai_dispatch::{ReportedCost, ReportedUsage};

#[derive(Deserialize)]
pub(crate) struct Incoming<Tokens> {
    pub(crate) usage: Option<ReportedUsage<Tokens>>,
    #[serde(flatten)]
    pub(crate) body: JsonObject,
}

#[derive(Serialize)]
pub(crate) struct Outgoing<Body, Tokens> {
    #[serde(flatten)]
    pub(crate) body: Body,
    pub(crate) usage: Tokens,
}

// Retain only the counters and the text needed by the shared fallback, within one stream budget.
const STREAM_BYTES: usize = 0x0080_0000;

pub struct Closing {
    pub body: JsonObject,
    pub visible: bool,
}

#[derive(Default)]
pub struct Accumulator {
    observed: StreamUsageState,
    reports: Vec<wire::Chunk>,
    cost: Option<ReportedCost>,
    closing: Option<Chunk>,
    bytes: usize,
    content: String,
    messages: Option<Vec<Message>>,
    pub finish_reason: Option<String>,
    pub last_report: Option<JsonObject>,
    sent_stop: bool,
    omit_usage: bool,
    header: Option<Decimal>,
}

impl Accumulator {
    #[must_use]
    pub fn new<M: Serialize>(include_usage: bool, messages: &M, header: Option<Decimal>) -> Self {
        let decoded = serde_json::to_value(messages)
            .and_then(serde_json::from_value)
            .ok();
        Self {
            omit_usage: !include_usage,
            messages: decoded,
            header,
            observed: StreamUsageState::default(),
            reports: Vec::new(),
            cost: None,
            closing: None,
            bytes: 0,
            content: String::new(),
            finish_reason: None,
            last_report: None,
            sent_stop: false,
        }
    }

    pub fn push(
        &mut self,
        event: &[u8],
        model: &str,
        mode: UsageMode,
    ) -> Result<Option<JsonObject>, ChunkError> {
        self.bytes = self.bytes.saturating_add(event.len());
        if self.bytes > STREAM_BYTES {
            return Err(ChunkError::from(serde_json::Error::custom(
                "chat stream exceeds 8 MiB",
            )));
        }
        let incoming: Incoming<StreamTokens> = serde_json::from_slice(event)?;
        let Some(mut projected) = parse_body(incoming.body, model, true)? else {
            return Ok(None);
        };
        let record: StreamRecord = serde_json::from_slice(event)?;
        self.observed.observe(&record);
        self.last_report = None;
        if let Some(report) = incoming.usage {
            self.last_report = Some(serde_json::from_slice(event)?);
            self.record(report);
        }
        let meaningful = projected.meaningful();
        let show = self.observe(&mut projected.chunk, meaningful);
        let visible = show.then(|| projected.render(mode)).transpose()?;
        self.keep_identity(projected.chunk);
        Ok(visible)
    }

    pub(crate) fn record(&mut self, report: ReportedUsage<StreamTokens>) {
        self.cost = report.cost.or_else(|| self.cost.take());
        self.reports.push(wire::Chunk {
            usage: UsageSlot::Key(Some(Box::new(report.tokens))),
            form: wire::ChunkForm::Dict,
            hidden_params: wire::HiddenParams::default(),
            choices: Vec::new(),
        });
    }

    fn observe(&mut self, chunk: &mut Chunk, meaningful: bool) -> bool {
        let mut show = meaningful;
        for choice in &mut chunk.choices {
            if let Some(text) = &choice.delta.content {
                self.content.push_str(text);
            }
            if let Some(reason) = choice.finish_reason.take() {
                self.finish_reason = Some(reason.clone());
                if !self.sent_stop && (!meaningful || (self.omit_usage && self.reports.is_empty()))
                {
                    self.sent_stop = true;
                    choice.finish_reason = Some(reason);
                    show = true;
                }
            }
        }
        show
    }

    fn keep_identity(&mut self, mut chunk: Chunk) {
        if let Some(previous) = self.closing.take() {
            chunk.service_tier = chunk.service_tier.or(previous.service_tier);
            chunk.system_fingerprint = chunk.system_fingerprint.or(previous.system_fingerprint);
        }
        chunk.choices = vec![Choice {
            index: 0,
            delta: Delta::default(),
            finish_reason: None,
            logprobs: None,
        }];
        self.closing = Some(chunk);
    }

    fn stop(&self) -> serde_json::Result<Option<JsonObject>> {
        let Some(mut terminal) = self.closing.as_ref().filter(|_| !self.sent_stop).cloned() else {
            return Ok(None);
        };
        if let Some(choice) = terminal.choices.first_mut() {
            let reason = self.finish_reason.as_deref().unwrap_or("stop");
            choice.finish_reason = Some(reason.to_owned());
        }
        serde_json::from_slice(&serde_json::to_vec(&terminal)?).map(Some)
    }

    pub fn finish(&mut self) -> serde_json::Result<Vec<Closing>> {
        let finished = mem::take(self);
        let mut frames = Vec::new();
        if let Some(body) = finished.stop()? {
            frames.push(Closing {
                body,
                visible: true,
            });
        }
        let Some(body) = &finished.closing else {
            return Ok(frames);
        };
        if !finished.omit_usage || !finished.reports.is_empty() || finished.header.is_some() {
            let usage = without_nulls(serde_json::to_value(finished.assemble(&body.model)?)?);
            let outgoing = Outgoing { body, usage };
            frames.push(Closing {
                body: serde_json::from_slice(&serde_json::to_vec(&outgoing)?)?,
                visible: !finished.omit_usage,
            });
        }
        Ok(frames)
    }

    pub(crate) fn assemble(&self, model: &str) -> serde_json::Result<wire::Usage> {
        let reasoning = self
            .closing
            .as_ref()
            .and_then(|_| self.observed.reasoning_tokens());
        let request = UsageRequest {
            chunks: &self.reports,
            model,
            completion_output: &self.content,
            messages: self.messages.as_deref(),
            reasoning_tokens: reasoning.and_then(|count| i64::try_from(count).ok()),
            count_prompt_tokens: None,
        };
        let counter = CollectedCounter::bundled()
            .ok_or_else(|| serde_json::Error::custom("missing bundled tokenizer"))?;
        let hooks = silent_hooks().map_err(serde_json::Error::custom)?;
        let mut usage = calculate_usage(&counter, &hooks, &request)
            .now_or_never()
            .ok_or_else(|| serde_json::Error::custom("pending token count"))?
            .map_err(serde_json::Error::custom)?;
        if let Some(details) = usage.prompt_tokens_details.as_mut() {
            for row in &self.reports {
                if let UsageSlot::Key(Some(record)) = &row.usage
                    && let Some(wire::DetailsField::Present(old)) = &record.prompt_tokens_details
                {
                    details.extra.extend(old.extra.clone());
                }
            }
        }
        usage.cost = match self.cost {
            Some(ReportedCost::Number(price)) => Some(price),
            Some(ReportedCost::Text(_) | ReportedCost::Breakdown(_)) | None => {
                self.header.filter(|cost| *cost > Decimal::ZERO)
            }
        };
        Ok(usage)
    }
}

pub(crate) struct Projected {
    pub(crate) chunk: Chunk,
    pub(crate) extensions: Vec<JsonObject>,
}

impl Projected {
    pub(crate) fn meaningful(&self) -> bool {
        self.chunk.choices.iter().any(|choice| {
            let delta = &choice.delta;
            let texts = [
                &delta.content,
                &delta.role,
                &delta.refusal,
                &delta.reasoning_content,
            ];
            choice.logprobs.is_some()
                || texts.into_iter().flatten().any(|text| !text.is_empty())
                || matches!(&delta.tool_calls, Some(calls) if !calls.is_empty())
                || delta.function_call.is_some()
                || matches!(&delta.thinking_blocks, Some(blocks) if !blocks.is_empty())
        }) || self
            .extensions
            .iter()
            .flat_map(JsonObject::values)
            .any(|value| match value {
                Json::Object(fields) => !fields.is_empty(),
                Json::List(items) => !items.is_empty(),
                Json::Text(_) | Json::Null | Json::Number(_) | Json::Bool(_) => false,
            })
    }

    pub(crate) fn render(&mut self, mode: UsageMode) -> Result<JsonObject, ChunkError> {
        let mut reply: JsonObject = serde_json::from_slice(&serde_json::to_vec(&self.chunk)?)?;
        if let Some(Json::List(choices)) = reply.get_mut("choices") {
            let mut trace = None;
            for (delta, mut extension) in choices
                .iter_mut()
                .filter_map(delta_fields)
                .zip(self.extensions.drain(..))
            {
                if let UsageMode::Grafted = mode
                    && let Some(Json::Object(fields)) =
                        extension.get_mut("provider_specific_fields")
                {
                    trace = fields.shift_remove("trace").or(trace);
                    if fields.is_empty() {
                        extension.shift_remove("provider_specific_fields");
                    }
                }
                delta.extend(extension);
            }
            if let Some(value) = trace {
                reply.insert(String::from("trace"), value);
            }
        }
        Ok(reply)
    }
}
