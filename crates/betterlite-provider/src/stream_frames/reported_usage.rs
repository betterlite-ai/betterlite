use std::mem;

use betterlite_http::error::HttpError;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::{
    chat::deployment::{ChatDeployment, Provider},
    stream::chunk::{Choice, Chunk, ChunkError, Delta},
    text_completion_stream::without_nulls,
};
use betterlite_redact::error::RedactionError;
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_usage_assembly::{
    UsageTokenCounter,
    wire::{Usage, UsageRecord as StreamTokens},
};
use betterlite_streaming::streamed_response_assembly::{
    AssemblyError, Request, records::Chunk as StreamRecord, response::Response,
    stream_chunk_builder,
};
use betterlite_tokenizer::count::request::Message;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize, de::Error as _};
use thiserror::Error;

use crate::bedrock_dispatch::frames::projection::{UsageMode, delta_fields, parse_body};
use crate::openai_dispatch::{ReportedCost, ReportedUsage};

pub(crate) type Incoming<T> = Frame<JsonObject, Option<ReportedUsage<T>>>;

#[derive(Deserialize, Serialize)]
pub(crate) struct Frame<Body, Tokens> {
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
    finish_reason: Option<String>,
    sent_stop: bool,
    omit_usage: bool,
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
            finish_reason: None,
            sent_stop: false,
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
        let Some(mut projected) = parse_body(incoming.body, &self.assembly_model, true)? else {
            return Ok((None, None));
        };
        let already_stopped = self.sent_stop;
        let show = self.visible(&mut projected)?;
        let mut body = projected.render(mode)?;
        if already_stopped && incoming.usage.is_none() && !body.contains_key("trace") {
            return Ok((None, None));
        }
        let mut private = show.then(|| body.clone());
        if let Some(report) = &incoming.usage {
            let mut original: JsonObject = serde_json::from_slice(event)?;
            if let Some(fields) = private {
                original.extend(fields);
            } else if !self.assembly_model.is_empty() {
                let model = Json::Text(self.assembly_model.clone());
                original.insert("model".to_owned(), model);
            }
            private = Some(original);
            if let Some(ReportedCost::Number(price)) = report.cost {
                self.cost = Some(price);
            }
        }
        let usage = incoming.usage.map(|report| report.tokens);
        // Projection supplies the empty arguments string for a name-only function delta.
        let record = Frame { body: &body, usage };
        self.chunks
            .push(serde_json::from_slice(&serde_json::to_vec(&record)?)?);
        self.keep_identity(projected.chunk, alias, &mut body);
        Ok((show.then_some(body), private))
    }

    fn visible(&mut self, projected: &mut Projected) -> Result<bool, ChunkError> {
        let mut show = projected.meaningful()?;
        for choice in &mut projected.chunk.choices {
            let Some(reason) = choice.finish_reason.take() else {
                continue;
            };
            self.finish_reason = Some(reason.clone());
            if !self.sent_stop && !show {
                self.sent_stop = true;
                choice.finish_reason = Some(reason);
                show = true;
            }
        }
        Ok(show)
    }

    #[must_use]
    pub fn is_terminal_reset(&self, provider: &str, error: &HttpError) -> bool {
        matches!(
            (provider, &self.finish_reason, error),
            ("openai" | "azure", Some(_), HttpError::Request(_))
        )
    }

    fn keep_identity(&mut self, mut chunk: Chunk, alias: &str, body: &mut JsonObject) {
        if !alias.is_empty() {
            alias.clone_into(&mut chunk.model);
            body.insert("model".to_owned(), Json::Text(chunk.model.clone()));
        }
        if let Some(previous) = self.closing.take() {
            chunk.service_tier = chunk.service_tier.or(previous.service_tier);
            chunk.system_fingerprint = chunk.system_fingerprint.or(previous.system_fingerprint);
        }
        chunk.choices = vec![Choice {
            index: 0,
            delta: Delta::default(),
            finish_reason: Some(self.finish_reason.as_deref().unwrap_or("stop").to_owned()),
            logprobs: None,
        }];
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
        if !finished.sent_stop {
            frames.push(serde_json::from_slice(&serde_json::to_vec(&body)?)?);
        }
        if let Some(choice) = body.choices.first_mut() {
            choice.finish_reason = None;
        }
        if finished.omit_usage {
            return Ok(frames);
        }
        let mut counted = match finished.assemble(counter, body.created).await {
            Ok(usage) => usage,
            Err(error) => {
                tracing::warn!(%error, "retrying stream assembly with usage only");
                for record in &mut finished.chunks {
                    record.choices.clear();
                }
                finished.assemble(counter, body.created).await?
            }
        };
        counted.cost = finished.cost;
        let usage = without_nulls(serde_json::to_value(counted)?);
        let report = Frame { body, usage };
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

pub(crate) struct Projected {
    pub(crate) chunk: Chunk,
    pub(crate) extensions: Vec<JsonObject>,
}

impl Projected {
    fn meaningful(&self) -> Result<bool, ChunkError> {
        let mut extra = self.extensions.iter().flat_map(JsonObject::values);
        for choice in &self.chunk.choices {
            let fields: JsonObject = serde_json::from_slice(&serde_json::to_vec(&choice.delta)?)?;
            if choice.logprobs.is_some() || fields.values().any(nonempty) {
                return Ok(true);
            }
        }
        Ok(extra.any(nonempty))
    }

    pub(crate) fn render(&mut self, mode: UsageMode) -> Result<JsonObject, ChunkError> {
        let mut reply: JsonObject = serde_json::from_slice(&serde_json::to_vec(&self.chunk)?)?;
        let Some(Json::List(choices)) = reply.get_mut("choices") else {
            return Ok(reply);
        };
        let mut trace = None;
        let deltas = choices.iter_mut().filter_map(delta_fields);
        for (delta, mut extension) in deltas.zip(self.extensions.drain(..)) {
            let provider = "provider_specific_fields";
            if matches!(mode, UsageMode::Grafted)
                && let Some(Json::Object(fields)) = extension.get_mut(provider)
            {
                trace = fields.shift_remove("trace").or(trace);
                extension.retain(|key, value| key != provider || nonempty(value));
            }
            delta.extend(extension);
        }
        if let Some(value) = trace {
            reply.insert(String::from("trace"), value);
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
