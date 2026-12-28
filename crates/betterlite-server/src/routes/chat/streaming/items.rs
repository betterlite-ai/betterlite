use std::sync::{Arc, PoisonError};
use std::{fmt::Display, io, mem};

use betterlite_core::cost::usage::provider_cost::hidden_response_cost;
use betterlite_http::{error::HttpError, proxy::timed_out};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::chat::{deployment::ChatDeployment, execution::ChatExecutor};
use betterlite_openai::stream::SseParser;
use betterlite_provider::stream_frames::reported_usage::{Accumulator, Closing};
use betterlite_tokenizer::count::Counter;
use futures_util::{StreamExt as _, stream::BoxStream};
use tokio::{runtime::Handle, task::JoinSet};

use crate::app::inference::chat_stream::assembly::{PartialCharge, StreamBilling as Billing};
use crate::app::inference::chat_stream::end_of_stream::{StreamEnd, fail_stream, finish_stream};
use crate::app::inference::failure_logging::FailureExit;
use crate::routes::completions::streaming::chunks::{Event, Origin, client_frame};
use crate::server::error::STREAM_FAILURE_MESSAGE;
use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, ItemStream, StreamFailure, StreamSnapshot as _,
};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

pub(crate) struct UpstreamItems {
    pub(crate) upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    pub(crate) model: String,
    pub(crate) include_usage: bool,
    pub(crate) executor: Arc<ChatExecutor>,
    pub(crate) counter: Arc<Counter>,
    pub(crate) hidden: JsonObject,
    pub(crate) end: StreamEnd,
}

pub(crate) type RelaySource = (UpstreamItems, Arc<Billing>);

impl From<UpstreamItems> for RelaySource {
    fn from(source: UpstreamItems) -> Self {
        let billing = Arc::new(Billing::from(&source));
        (source, billing)
    }
}

// the generator writes its own [DONE], so the provider's never becomes an item
pub(crate) fn upstream_items<Source>(input: Source, deployment: &ChatDeployment) -> ItemStream
where
    RelaySource: From<Source>,
{
    let (source, billing) = RelaySource::from(input);
    let header = hidden_response_cost(Some(&source.hidden)).ok().flatten();
    let messages = source.end.log.collected().messages;
    let mut reader = Reader {
        remaining: source.executor.client.limits.body_bytes,
        usage: Accumulator::new(billing.pricing.is_none(), &messages, header),
        stopped: false,
        source,
        origin: Origin::from(deployment),
        parser: SseParser::default(),
        billing,
    };
    async_stream::stream! {
        loop {
            let mut items = Vec::new();
            let result = Box::pin(reader.read(&mut items)).await;
            if let Err(failure) = &result {
                Box::pin(reader.fail(failure)).await;
            }
            for item in items {
                yield Ok(item);
            }
            match result {
                Ok(false) => continue,
                Ok(true) => finish_stream(&reader.source.end).await,
                Err(failure) => yield Err(failure),
            }
            return;
        }
    }
    .boxed()
}

// A final unterminated SSE event can still carry the provider's last usage report.
pub(super) async fn next_batch(
    upstream: &mut BoxStream<'static, Result<Vec<u8>, HttpError>>,
    parser: &mut SseParser,
    origin: &Origin,
    usage: &Accumulator,
) -> io::Result<(Vec<Vec<u8>>, bool)> {
    let read = upstream.next().await.transpose().map_err(timed_out);
    if matches!(read, Err(HttpError::Request(_)))
        && let Origin::Provider(provider) = origin
        && usage.accepts_disconnect(&provider.slug)
    {
        return Ok((Vec::new(), true));
    }
    let next = read.map_err(io::Error::other)?;
    let mut events = match next.as_deref() {
        Some(bytes) => parser.push(bytes).map_err(io::Error::other)?,
        None => parser.finish(),
    };
    let done = events.iter().position(|event| event == b"[DONE]");
    events.truncate(done.unwrap_or(events.len()));
    Ok((events, next.is_none() || done.is_some()))
}

pub(super) async fn close(
    usage: &mut Accumulator,
    counter: &Arc<Counter>,
) -> io::Result<Vec<Closing>> {
    let mut collected = mem::take(usage);
    let tokens = Arc::clone(counter);
    let mut jobs = JoinSet::new();
    jobs.spawn_blocking(move || Handle::current().block_on(collected.finish(tokens.as_ref())));
    jobs.join_next()
        .await
        .ok_or_else(|| io::Error::other("missing stream assembly"))?
        .map_err(io::Error::other)?
        .map_err(io::Error::other)
}

struct Reader {
    source: UpstreamItems,
    origin: Origin,
    parser: SseParser,
    usage: Accumulator,
    billing: Arc<Billing>,
    remaining: usize,
    stopped: bool,
}

impl Reader {
    async fn fail(&mut self, failure: &StreamFailure) {
        if self.billing.pricing.is_some()
            && let Some((body, cost)) = self.billing.finish(&self.source.model).await
        {
            self.log(body);
            if let Some(exit) = &mut self.source.end.failure {
                *exit = Arc::new(FailureExit {
                    runtime: Arc::clone(&exit.runtime),
                    proxy_logging: Arc::clone(&exit.proxy_logging),
                    costs: Some(Arc::new(PartialCharge(cost))),
                });
            }
        }
        Box::pin(fail_stream(&self.source.end, failure)).await;
    }

    async fn read(&mut self, items: &mut Vec<StreamItem>) -> Result<bool, StreamFailure> {
        let upstream = &mut self.source.upstream;
        let batch = next_batch(upstream, &mut self.parser, &self.origin, &self.usage).await;
        let (events, finished) = batch.map_err(|error| relay_failure(&error))?;
        for event in events {
            if let Some(body) = self.decode(&event)? {
                items.push(self.logged_chunk(body));
            }
        }
        if !finished {
            return Ok(false);
        }
        let priced = self.billing.pricing.is_some();
        let mut frames = Vec::new();
        if !priced || !self.stopped {
            let closed = close(&mut self.usage, &self.source.counter).await;
            frames = closed.map_err(|error| relay_failure(&error))?;
        }
        let report = if priced {
            let billed = Box::pin(self.billing.finish(&self.source.model)).await;
            billed.map(|(body, _)| body)
        } else {
            frames.pop().map(|frame| frame.body)
        };
        let pending = frames.into_iter().find(|frame| frame.visible);
        if let Some(stop) = pending.filter(|_| !self.stopped) {
            items.push(self.logged_chunk(stop.body));
        }
        if let Some(body) = report {
            let item = self.logged_chunk(body);
            items.extend(self.source.include_usage.then_some(item));
        }
        Ok(true)
    }

    fn decode(&mut self, event: &[u8]) -> Result<Option<JsonObject>, StreamFailure> {
        let source = &self.source;
        let redactor = Some(&source.executor.redactor);
        let sanitized = match Event::decode(event, &source.model, &self.origin, redactor) {
            Ok(Event::Chunk(bytes)) => bytes,
            Ok(Event::Failed(envelope)) => return Err(provider_failure(&envelope)),
            Err(error) => return Err(relay_failure(&error)),
        };
        let left = self.remaining.checked_sub(sanitized.len());
        self.remaining =
            left.ok_or_else(|| relay_failure(&"chat stream exceeded the body limit"))?;
        let retained = self.billing.retain(&sanitized);
        let private = retained.map_err(|error| relay_failure(&error))?;
        if private && self.billing.pricing.is_some() {
            return Ok(None);
        }
        let mut body = client_frame(&sanitized, &source.model, &mut self.usage, &self.origin)
            .map_err(|error| relay_failure(&error))?;
        if let Some(chunk) = &mut body {
            self.preserve_stop(chunk);
        } else if let Some(report) = self.usage.billing_chunk(None)
            && source.end.logging.logged.is_some()
        {
            self.log(report);
        }
        Ok(body)
    }

    fn preserve_stop(&mut self, body: &mut JsonObject) {
        let records = &self.billing.records;
        let chunks = records.lock().unwrap_or_else(PoisonError::into_inner);
        // Keep a trailing text delta and its stop together once the stream has started.
        if !self.stopped
            && let [_, .., last] = chunks.as_slice()
            && let Some(row) = last.choices.first()
            && let Some(reason) = &row.finish_reason
            && let Some(Json::List(choices)) = body.get_mut("choices")
            && let Some(Json::Object(choice)) = choices.first_mut()
        {
            choice.insert("finish_reason".to_owned(), Json::Text(reason.clone()));
            self.stopped = true;
        }
    }

    fn log(&self, mut body: JsonObject) {
        if !self.source.hidden.is_empty() && !body.contains_key("_hidden_params") {
            let hidden = Json::Object(self.source.hidden.clone());
            body.insert("_hidden_params".to_owned(), hidden);
        }
        let stream = &self.source.end.log.stream;
        let mut log = stream.lock().unwrap_or_else(PoisonError::into_inner);
        log.chunks.push(body);
    }

    fn logged_chunk(&mut self, mut body: JsonObject) -> StreamItem {
        if let Some(billed) = self.usage.billing_chunk(Some(&body)) {
            self.log(billed);
        }
        body.shift_remove("_hidden_params");
        StreamItem::Chunk(StreamChunk {
            body,
            kind: ChunkKind::ModelStream,
            hidden: self.source.hidden.clone(),
        })
    }
}

pub(crate) fn relay_failure(error: &dyn Display) -> StreamFailure {
    tracing::warn!(%error, "the chat provider stream failed");
    StreamFailure {
        message: STREAM_FAILURE_MESSAGE.to_owned(),
        error_type: FailureType::Null,
        param: FailureParam::Null,
        status_code: Some(500),
        code: None,
        body: None,
        kind: FailureKind::Other,
    }
}

fn provider_failure(envelope: &[u8]) -> StreamFailure {
    let failure = relay_failure(&"the provider sent an error event");
    match serde_json::from_slice::<JsonObject>(envelope) {
        Ok(mut body) => reported_failure(failure, body.shift_remove("error").as_ref()),
        Err(parse) => relay_failure(&parse),
    }
}

pub(crate) fn reported_failure(mut failure: StreamFailure, error: Option<&Json>) -> StreamFailure {
    let Some(Json::Object(fields)) = error else {
        return failure;
    };
    if let Some(Json::Text(message)) = fields.get("message") {
        failure.message.clone_from(message);
    }
    failure.error_type = match fields.get("type") {
        None => FailureType::Missing,
        Some(Json::Text(text)) => FailureType::Text(text.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            FailureType::Null
        }
    };
    failure.param = match fields.get("param") {
        None => FailureParam::Missing,
        Some(Json::Text(text)) => FailureParam::Text(text.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            FailureParam::Null
        }
    };
    let status = match fields.get("code") {
        Some(Json::Text(text)) => text.parse::<u16>().ok(),
        Some(Json::Number(number)) => number.to_string().parse::<u16>().ok(),
        Some(Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_)) | None => None,
    };
    failure.status_code = Some(status.unwrap_or(500));
    failure
}

mod tests;
