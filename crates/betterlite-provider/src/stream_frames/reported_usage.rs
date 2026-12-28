use std::mem;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::stream::chunk::{Choice, Chunk, ChunkError, Delta};
use betterlite_openai::text_completion_stream::without_nulls;
use betterlite_redact::error::RedactionError;
use betterlite_streaming::collected_assembly::{
    counter::CollectedCounter,
    silent::{NoCosts, silent_hooks},
};
use betterlite_streaming::stream_usage_assembly::{
    UsageTokenCounter, wire::UsageRecord as StreamTokens,
};
use betterlite_streaming::streamed_response_assembly::{
    AssemblyError, Request, records::Chunk as StreamRecord, response::Response,
    stream_chunk_builder,
};
use betterlite_tokenizer::count::request::Message;
use futures_util::FutureExt as _;
use rust_decimal::Decimal;
use serde::de::Error as _;
use serde::{Deserialize, Serialize};
use thiserror::Error;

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

#[derive(Debug, Error)]
pub enum ClosingError {
    #[error("invalid closing chunk")]
    Json(#[from] serde_json::Error),
    #[error("cannot initialize the assembly redactor")]
    Redaction(#[from] RedactionError),
    #[error("cannot assemble stream usage")]
    Assembly(#[from] AssemblyError),
    #[error("cannot load the bundled tokenizer")]
    Counter,
    #[error("collected stream assembly did not complete synchronously")]
    Pending,
    #[error("no assembled chat response")]
    Missing,
}

// The builder joins tool calls and reasoning across events. Bound the total retained input.
const STREAM_BYTES: usize = 0x0080_0000;

pub struct Closing {
    pub body: JsonObject,
    pub visible: bool,
}

#[derive(Default)]
pub struct Accumulator {
    chunks: Vec<StreamRecord>,
    cost: Option<Decimal>,
    closing: Option<Chunk>,
    bytes: usize,
    messages: Option<Vec<Message>>,
    finish_reason: Option<String>,
    last_report: Option<JsonObject>,
    sent_stop: bool,
    omit_usage: bool,
}

impl Accumulator {
    #[must_use]
    pub fn new<M>(include_usage: bool, messages: &M, header: Option<Decimal>) -> Self
    where
        M: Serialize,
    {
        let decoded = serde_json::to_value(messages)
            .and_then(serde_json::from_value)
            .ok();
        Self {
            omit_usage: !include_usage,
            messages: decoded,
            chunks: Vec::new(),
            cost: header.filter(|cost| *cost > Decimal::ZERO),
            closing: None,
            bytes: 0,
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
        let mut record: StreamRecord = serde_json::from_slice(event)?;
        self.last_report = None;
        if let Some(report) = incoming.usage {
            self.last_report = Some(serde_json::from_slice(event)?);
            if let Some(ReportedCost::Number(price)) = report.cost {
                self.cost = Some(price);
            }
            record.usage = Some(serde_json::to_value(report.tokens)?);
        }
        self.chunks.push(record);
        let show = self.observe(&mut projected.chunk, projected.meaningful);
        let visible = show.then(|| projected.render(mode)).transpose()?;
        self.keep_identity(projected.chunk);
        Ok(visible)
    }

    pub fn billing_chunk(&mut self, visible: Option<&JsonObject>) -> Option<JsonObject> {
        if let Some(report) = self.last_report.take() {
            return Some(report);
        }
        visible.cloned()
    }

    #[must_use]
    pub fn accepts_disconnect(&self, provider: &str) -> bool {
        match provider {
            "openai" | "azure" => self.finish_reason.is_some(),
            _ => false,
        }
    }

    fn observe(&mut self, chunk: &mut Chunk, meaningful: bool) -> bool {
        let mut show = meaningful;
        for choice in &mut chunk.choices {
            let Some(reason) = choice.finish_reason.take() else {
                continue;
            };
            self.finish_reason = Some(reason.clone());
            if !self.sent_stop && !meaningful {
                self.sent_stop = true;
                choice.finish_reason = Some(reason);
                show = true;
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

    fn stop(&self) -> serde_json::Result<Vec<Closing>> {
        let Some(mut terminal) = self.closing.as_ref().filter(|_| !self.sent_stop).cloned() else {
            return Ok(Vec::new());
        };
        if let Some(choice) = terminal.choices.first_mut() {
            let reason = self.finish_reason.as_deref().unwrap_or("stop");
            choice.finish_reason = Some(reason.to_owned());
        }
        let body = serde_json::from_slice(&serde_json::to_vec(&terminal)?)?;
        Ok(vec![Closing {
            body,
            visible: true,
        }])
    }

    pub fn finish(&mut self) -> Result<Vec<Closing>, ClosingError> {
        if self.closing.is_none() {
            return Ok(Vec::new());
        }
        let counter = CollectedCounter::bundled().ok_or(ClosingError::Counter)?;
        self.finish_with(&counter)
            .now_or_never()
            .ok_or(ClosingError::Pending)?
    }

    pub async fn finish_with(
        &mut self,
        counter: &dyn UsageTokenCounter,
    ) -> Result<Vec<Closing>, ClosingError> {
        let finished = mem::take(self);
        let mut frames = finished.stop()?;
        let Some(body) = &finished.closing else {
            return Ok(frames);
        };
        let reported = finished.chunks.iter().any(|chunk| chunk.usage.is_some());
        if finished.omit_usage && !reported && finished.cost.is_none() {
            return Ok(frames);
        }
        let request = Request {
            chunks: Some(&finished.chunks),
            messages: finished.messages.as_deref(),
            logging: None,
            costs: &NoCosts,
            counter,
            count_prompt_tokens: None,
            metadata: None,
            now: i64::try_from(body.created).unwrap_or(i64::MAX),
        };
        let Some(Response::Chat(mut chat)) =
            stream_chunk_builder(&request, &silent_hooks()?).await?
        else {
            return Err(ClosingError::Missing);
        };
        chat.usage.cost = finished.cost;
        let usage = without_nulls(serde_json::to_value(chat.usage)?);
        frames.push(Closing {
            body: serde_json::from_slice(&serde_json::to_vec(&Outgoing { body, usage })?)?,
            visible: !finished.omit_usage,
        });
        Ok(frames)
    }
}

pub(crate) struct Projected {
    pub(crate) chunk: Chunk,
    pub(crate) extensions: Vec<JsonObject>,
    pub(crate) meaningful: bool,
}

impl Projected {
    pub(crate) fn render(&mut self, mode: UsageMode) -> Result<JsonObject, ChunkError> {
        let mut reply: JsonObject = serde_json::from_slice(&serde_json::to_vec(&self.chunk)?)?;
        let Some(Json::List(choices)) = reply.get_mut("choices") else {
            return Ok(reply);
        };
        let mut trace = None;
        for (delta, mut extension) in choices
            .iter_mut()
            .filter_map(delta_fields)
            .zip(self.extensions.drain(..))
        {
            if matches!(mode, UsageMode::Grafted)
                && let Some(Json::Object(fields)) = extension.get_mut("provider_specific_fields")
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
        Ok(reply)
    }
}
