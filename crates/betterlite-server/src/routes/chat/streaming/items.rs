use std::fmt::Display;
use std::sync::{Arc, PoisonError};
use std::{io, mem};

use betterlite_core::cost::usage::provider_cost::hidden_response_cost;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::timed_out;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::stream::SseParser;
use betterlite_provider::stream_frames::reported_usage::{Accumulator, Closing};
use betterlite_tokenizer::count::Counter;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use tokio::{runtime::Handle, task::JoinSet};

use crate::app::inference::chat_stream::end_of_stream::{StreamEnd, fail_stream, finish_stream};
use crate::routes::completions::streaming::chunks::{Event, Origin, client_frame};
use crate::server::error::STREAM_FAILURE_MESSAGE;
use crate::sse_data_generator::types::StreamSnapshot as _;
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

// the generator writes its own [DONE], so the provider's never becomes an item
pub(crate) fn upstream_items(source: UpstreamItems, deployment: &ChatDeployment) -> ItemStream {
    let header = hidden_response_cost(Some(&source.hidden)).ok().flatten();
    let messages = source.end.log.collected().messages;
    let usage = Accumulator::new(source.include_usage, &messages, header);
    let mut reader = Reader {
        source,
        origin: Origin::from(deployment),
        parser: SseParser::default(),
        usage,
    };
    async_stream::stream! {
        loop {
            let read = reader.read().await;
            // only a failed read ends on an error, and the wrapper logs it before the generator sees it
            if let Some(Err(failure)) = read.items.last() {
                Box::pin(fail_stream(&reader.source.end, failure)).await;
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
    if let Some(position) = done {
        events.truncate(position);
    }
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
}

impl Reader {
    async fn read(&mut self) -> Read {
        let upstream = &mut self.source.upstream;
        let batch = next_batch(upstream, &mut self.parser, &self.origin, &self.usage).await;
        let (events, finished) = match batch {
            Ok(pair) => pair,
            Err(error) => return failed_read(&error),
        };
        let mut read = self.decoded(events);
        if !finished || matches!(read.ending, Ending::Failed) {
            return read;
        }
        let frames = match close(&mut self.usage, &self.source.counter).await {
            Ok(frames) => frames,
            Err(error) => {
                read.items.push(Err(relay_failure(&error)));
                read.ending = Ending::Failed;
                return read;
            }
        };
        read.ending = Ending::Finished;
        for frame in frames {
            let item = self.logged_chunk(frame.body);
            read.items.extend(frame.visible.then_some(Ok(item)));
        }
        read
    }

    fn decoded(&mut self, events: Vec<Vec<u8>>) -> Read {
        let mut items = Vec::with_capacity(events.len());
        for event in events {
            match self.decode(&event) {
                Decoded::Chunk(body) => items.push(Ok(self.logged_chunk(body))),
                Decoded::Skipped => {}
                Decoded::Failed(failure) => {
                    items.push(Err(failure));
                    return Read {
                        items,
                        ending: Ending::Failed,
                    };
                }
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
        match client_frame(&sanitized, &source.model, &mut self.usage, &self.origin) {
            Ok(Some(body)) => Decoded::Chunk(body),
            Ok(None) => {
                if let Some(report) = self.usage.billing_chunk(None) {
                    self.log(report);
                }
                Decoded::Skipped
            }
            Err(error) => Decoded::Failed(relay_failure(&error)),
        }
    }

    fn log(&self, mut body: JsonObject) {
        if !self.source.hidden.is_empty() {
            body.insert(
                String::from("_hidden_params"),
                Json::Object(self.source.hidden.clone()),
            );
        }
        self.source
            .end
            .log
            .stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .chunks
            .push(body);
    }

    fn logged_chunk(&mut self, body: JsonObject) -> StreamItem {
        if let Some(billed) = self.usage.billing_chunk(Some(&body)) {
            self.log(billed);
        }
        StreamItem::Chunk(StreamChunk {
            body,
            kind: ChunkKind::ModelStream,
            hidden: self.source.hidden.clone(),
        })
    }
}

fn failed_read(error: &dyn Display) -> Read {
    Read {
        items: vec![Err(relay_failure(error))],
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
