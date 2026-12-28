use super::render::{close, next_batch};
use crate::sse_data_generator::types::StreamSnapshot as _;
use betterlite_core::cost::usage::provider_cost::hidden_response_cost;
use betterlite_provider::stream_frames::reported_usage::Accumulator;
use betterlite_tokenizer::count::Counter;
use std::fmt::Display;
use std::sync::{Arc, PoisonError};

use betterlite_http::error::HttpError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::stream::SseParser;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use crate::app::inference::chat_stream::assembly::{PartialCharge, StreamBilling as Billing};
use crate::app::inference::chat_stream::end_of_stream::{StreamEnd, fail_stream, finish_stream};
use crate::app::inference::failure_logging::FailureExit;
use crate::routes::completions::streaming::chunks::{Event, Origin, client_frame};
use crate::server::error::STREAM_FAILURE_MESSAGE;
use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, ItemStream, StreamFailure,
};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

type Item = Result<StreamItem, StreamFailure>;

// The provider's SSE as CustomStreamWrapper hands it to the generator, one chunk per event
pub(crate) struct UpstreamItems {
    pub(crate) upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    pub(crate) model: String,
    pub(crate) include_usage: bool,
    pub(crate) executor: Arc<ChatExecutor>,
    pub(crate) counter: Arc<Counter>,
    pub(crate) hidden: JsonObject,
    pub(crate) end: StreamEnd,
}

#[derive(Clone, Copy)]
enum Ending {
    Open,
    Finished,
    Failed,
}

struct Read {
    items: Vec<Item>,
    ending: Ending,
}

enum Decoded {
    Chunk(JsonObject),
    Skipped,
    Failed(StreamFailure),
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
        report: None,
        usage: Accumulator::new(billing.pricing.is_none(), &messages, header),
        remaining: source.executor.client.limits.body_bytes,
        source,
        origin: Origin::from(deployment),
        parser: SseParser::default(),
        billing,
    };
    async_stream::stream! {
        loop {
            let read = reader.read().await;
            // only a failed read ends on an error, and the wrapper logs it before the generator sees it
            if let Some(Err(failure)) = read.items.last() {
                Box::pin(reader.fail(failure)).await;
            }
            for item in read.items {
                yield item;
            }
            match read.ending {
                Ending::Open => {}
                Ending::Finished => {
                    finish_stream(&reader.source.end).await;
                    return;
                }
                Ending::Failed => return,
            }
        }
    }
    .boxed()
}

struct Reader {
    source: UpstreamItems,
    origin: Origin,
    parser: SseParser,
    billing: Arc<Billing>,
    remaining: usize,
    usage: Accumulator,
    report: Option<JsonObject>,
}

impl Reader {
    async fn fail(&mut self, failure: &StreamFailure) {
        if self.billing.pricing.is_some()
            && let Some((body, cost)) = self.billing.finish(&self.source.model).await
        {
            let _logged = self.logged_chunk(body);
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

    async fn read(&mut self) -> Read {
        let upstream = &mut self.source.upstream;
        let mut events =
            match next_batch(upstream, &mut self.parser, &self.origin, &self.usage).await {
                Ok(batch_events) => batch_events,
                Err(error) => return failed_read(Vec::new(), relay_failure(&error)),
            };
        let done = events.iter().position(|event| event == b"[DONE]");
        events.truncate(done.unwrap_or(events.len()));
        let mut read = self.decoded(events);
        if done.is_none() || matches!(read.ending, Ending::Failed) {
            return read;
        }
        let source = &self.source;
        let mut frames = match close(&mut self.usage, &source.counter, &source.end.tracker).await {
            Ok(frames) => frames,
            Err(error) => return failed_read(read.items, relay_failure(&error)),
        };
        let report = match &self.billing.pricing {
            Some(_) => Box::pin(self.billing.finish(&source.model)).await.unzip().0,
            None => frames.pop(),
        };
        read.items
            .extend(frames.into_iter().map(|frame| Ok(self.logged_chunk(frame))));
        let item = report.map(|body| self.logged_chunk(body));
        if self.source.include_usage {
            read.items.extend(item.map(Ok));
        }
        read.ending = Ending::Finished;
        read
    }

    fn decoded(&mut self, events: Vec<Vec<u8>>) -> Read {
        let mut items = Vec::with_capacity(events.len());
        for event in events {
            match self.decode(&event) {
                Decoded::Chunk(body) => items.push(Ok(self.logged_chunk(body))),
                Decoded::Skipped => {}
                Decoded::Failed(failure) => return failed_read(items, failure),
            }
        }
        Read {
            items,
            ending: Ending::Open,
        }
    }

    fn decode(&mut self, event: &[u8]) -> Decoded {
        let source = &self.source;
        let redactor = Some(&source.executor.redactor);
        let sanitized = match Event::decode(event, &source.model, &self.origin, redactor) {
            Ok(Event::Chunk(bytes)) => bytes,
            Ok(Event::Failed(envelope)) => return Decoded::Failed(provider_failure(&envelope)),
            Err(error) => return Decoded::Failed(relay_failure(&error)),
        };
        let Some(left) = self.remaining.checked_sub(sanitized.len()) else {
            return Decoded::Failed(relay_failure(&"chat stream exceeded the body limit"));
        };
        self.remaining = left;
        let (visible, record) = match client_frame(&sanitized, "", &mut self.usage, &self.origin) {
            Ok((client, Some(logged))) => (client, logged),
            Ok((_, None)) => return Decoded::Skipped,
            Err(error) => return Decoded::Failed(relay_failure(&error)),
        };
        if self.billing.pricing.is_some()
            && let Err(error) =
                serde_json::to_vec(&record).and_then(|bytes| self.billing.retain(&bytes))
        {
            return Decoded::Failed(relay_failure(&error));
        }
        if let Some(body) = visible {
            self.report = Some(record);
            return Decoded::Chunk(body);
        }
        let _logged = self.logged_chunk(record);
        Decoded::Skipped
    }

    fn logged_chunk(&mut self, mut body: JsonObject) -> StreamItem {
        let mut logged = self.report.take().unwrap_or_else(|| body.clone());
        if !self.source.hidden.is_empty() && !logged.contains_key("_hidden_params") {
            let hidden = Json::Object(self.source.hidden.clone());
            logged.insert("_hidden_params".to_owned(), hidden);
        }
        self.source
            .end
            .log
            .stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .chunks
            .push(logged);
        if !self.source.model.is_empty() {
            body.insert("model".to_owned(), Json::Text(self.source.model.clone()));
        }
        body.shift_remove("_hidden_params");
        StreamItem::Chunk(StreamChunk {
            body,
            kind: ChunkKind::ModelStream,
            hidden: self.source.hidden.clone(),
        })
    }
}

fn failed_read(mut items: Vec<Item>, failure: StreamFailure) -> Read {
    items.push(Err(failure));
    Read {
        items,
        ending: Ending::Failed,
    }
}

// a stream that breaks is an exception in CustomStreamWrapper, which the generator writes as its error event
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

// the provider's own error event, already classified and sanitized, raised with its type, param and status
fn provider_failure(envelope: &[u8]) -> StreamFailure {
    let failure = relay_failure(&"the provider sent an error event");
    match serde_json::from_slice::<JsonObject>(envelope) {
        Ok(mut body) => reported_failure(failure, body.shift_remove("error").as_ref()),
        Err(parse) => relay_failure(&parse),
    }
}

// what an error event's error object sets on the failure it raises; a text completion stream reads it off its decoded chunk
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
