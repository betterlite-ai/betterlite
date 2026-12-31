use super::render::{Batch, close, next_batch, stream_chunk};
use crate::routes::chat::routed::stream::{RoutedItems, event as routed_event};
use crate::sse_data_generator::types::StreamSnapshot as _;
use betterlite_core::cost::usage::provider_cost::hidden_response_cost;
use betterlite_provider::stream_frames::reported_usage::Accumulator;
use betterlite_tokenizer::count::Counter;
use opentelemetry::Context;
use std::fmt::Display;
use std::sync::{Arc, PoisonError};
use std::vec::IntoIter;

use betterlite_http::error::{ProviderFailure, StreamReadError};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::stream::SseParser;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use crate::app::inference::chat_stream::assembly::{PartialCharge, StreamBilling as Billing};
use crate::app::inference::chat_stream::end_of_stream::{StreamEnd, fail_stream, finish_stream};
use crate::app::inference::chat_stream::logging::finish_billing;
use crate::app::inference::failure_logging::FailureExit;
use crate::routes::completions::streaming::chunks::{Event, Origin, client_frame};
use crate::routes::completions::streaming::frames::failure_envelope;
use crate::server::error::{STREAM_FAILURE_MESSAGE, reported_status};
use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, ItemStream, StreamFailure,
};
use crate::stream_chunks::StreamItem;

type Item = Result<StreamItem, StreamFailure>;

// The provider's SSE as CustomStreamWrapper hands it to the generator, one chunk per event
pub(crate) struct UpstreamItems {
    pub(crate) upstream: BoxStream<'static, Result<Vec<u8>, StreamReadError>>,
    pub(crate) model: String,
    pub(crate) include_usage: bool,
    pub(crate) executor: Arc<ChatExecutor>,
    pub(crate) counter: Arc<Counter>,
    pub(crate) hidden: JsonObject,
    pub(crate) end: StreamEnd,
}

enum Read {
    Visible(StreamItem),
    Finished(Vec<Item>),
    Failed(StreamFailure),
}

enum Decoded {
    Chunk(JsonObject),
    Skipped,
    Done,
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
    let (mut source, billing) = RelaySource::from(input);
    let routed = Context::current().get::<RoutedItems>().and_then(|route| {
        source.hidden.clone_from(&route.1);
        let slot = &route.0;
        slot.lock().unwrap_or_else(PoisonError::into_inner).take()
    });
    let header = hidden_response_cost(Some(&source.hidden)).ok().flatten();
    let messages = source.end.log.collected().messages;
    let limit = source.executor.client.limits.body_bytes;
    let model = Some(deployment.provider.clone());
    let mut reader = Reader {
        routed,
        report: None,
        usage: Accumulator::new(billing.pricing.is_none(), &messages, header, limit, model),
        source,
        origin: Origin::from(deployment),
        parser: SseParser::default(),
        buffered: IntoIter::default(),
        billing,
        sent: false,
    };
    async_stream::stream! {
        loop {
            match reader.read().await {
                Read::Visible(item) => yield Ok(item),
                Read::Finished(items) => {
                    for item in items {
                        yield item;
                    }
                    finish_stream(&reader.source.end).await;
                    return;
                }
                Read::Failed(failure) => {
                    Box::pin(reader.fail(&failure)).await;
                    yield Err(failure);
                    return;
                }
            }
        }
    }
    .boxed()
}

struct Reader {
    routed: Option<ItemStream>,
    source: UpstreamItems,
    origin: Origin,
    parser: SseParser,
    buffered: IntoIter<Vec<u8>>,
    billing: Arc<Billing>,
    usage: Accumulator,
    report: Option<JsonObject>,
    // whether a chunk reached the client, which decides how a provider failure reads
    sent: bool,
}

impl Reader {
    async fn fail(&mut self, failure: &StreamFailure) {
        if self.billing.pricing.is_some()
            && let Some((body, cost)) = finish_billing(&self.billing).await
        {
            let _logged = self.logged_chunk(body, None);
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

    async fn next_event(&mut self) -> Result<Vec<u8>, StreamFailure> {
        if let Some(items) = &mut self.routed {
            return routed_event(items, &mut self.source.hidden).await;
        }
        loop {
            let Some(event) = self.buffered.next() else {
                let upstream = &mut self.source.upstream;
                let read = next_batch(upstream, &mut self.parser, &self.origin, &self.usage).await;
                self.buffered = match read {
                    Ok(Batch::Events(events)) => events.into_iter(),
                    Ok(Batch::Failed(failure)) => return Err(self.refused(&failure)),
                    Err(error) => return Err(relay_failure(&error)),
                };
                continue;
            };
            return Ok(event);
        }
    }

    async fn read(&mut self) -> Read {
        loop {
            let event = match self.next_event().await {
                Ok(event) => event,
                Err(failure) => return Read::Failed(failure),
            };
            match self.decode(&event) {
                Decoded::Chunk(body) => {
                    self.sent = true;
                    return Read::Visible(self.logged_chunk(body, None));
                }
                Decoded::Skipped => {}
                Decoded::Done => {
                    let source = &self.source;
                    let (mut frames, wrapper) =
                        match close(&mut self.usage, &source.counter, &source.end.tracker).await {
                            Ok(frames) => frames,
                            Err(error) => return Read::Failed(relay_failure(&error)),
                        };
                    let report = match &self.billing.pricing {
                        Some(_) => finish_billing(&self.billing).await.unzip().0,
                        None => frames.pop(),
                    };
                    let mut items: Vec<_> = frames
                        .into_iter()
                        .map(|frame| Ok(self.logged_chunk(frame, wrapper.clone())))
                        .collect();
                    let item = report.map(|body| self.logged_chunk(body, wrapper));
                    items.extend(item.filter(|_| self.source.include_usage).map(Ok));
                    return Read::Finished(items);
                }
                Decoded::Failed(failure) => return Read::Failed(failure),
            }
        }
    }

    // before any chunk a provider failure keeps the relay's own 500, as a broken read always did
    fn refused(&self, failure: &ProviderFailure) -> StreamFailure {
        if !self.sent {
            return relay_failure(&"the provider failed the stream before any content");
        }
        let redactor = Some(&self.source.executor.redactor);
        match failure_envelope(failure, &self.source.model, &self.origin, redactor) {
            Ok(envelope) => provider_failure(envelope.as_bytes()),
            Err(error) => relay_failure(&error),
        }
    }

    fn decode(&mut self, event: &[u8]) -> Decoded {
        if event == b"[DONE]" {
            return Decoded::Done;
        }
        let source = &self.source;
        let redactor = Some(&source.executor.redactor);
        let sanitized = match Event::decode(event, &source.model, &self.origin, redactor, self.sent)
        {
            Ok(Event::Chunk(bytes)) => bytes,
            Ok(Event::Failed(envelope)) => return Decoded::Failed(provider_failure(&envelope)),
            Err(error) => return Decoded::Failed(relay_failure(&error)),
        };
        let (visible, record) = match client_frame(&sanitized, "", &mut self.usage, &self.origin) {
            Ok((client, Some(logged))) => (client, logged),
            Ok((_, None)) => {
                let records = &self.billing.records;
                let mut retained = records.lock().unwrap_or_else(PoisonError::into_inner);
                self.usage.refresh_retained_fingerprint(&mut retained);
                return Decoded::Skipped;
            }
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
        let _logged = self.logged_chunk(record, None);
        Decoded::Skipped
    }

    fn logged_chunk(&mut self, body: JsonObject, wrapper: Option<String>) -> StreamItem {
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
        stream_chunk(body, self.source.hidden.clone(), wrapper)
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
    let status = fields.get("code").and_then(reported_status);
    failure.status_code = Some(status.unwrap_or(500));
    failure
}

mod tests;
