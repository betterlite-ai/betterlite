use std::fmt::Display;
use std::sync::{Arc, PoisonError};

use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_http::error::HttpError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::deployment::request_params::merged_request;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::stream::SseParser;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use crate::app::inference::chat_stream::assembly::StreamBilling;
use crate::app::inference::chat_stream::end_of_stream::{StreamEnd, fail_stream, finish_stream};
use crate::routes::completions::streaming::chunks::{Event, Origin, client_frame};
use crate::server::error::STREAM_FAILURE_MESSAGE;
use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, ItemStream, StreamFailure,
};
use crate::state::ServerState;
use crate::stream_chunks::serialize::is_usage_artifact;
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

type Item = Result<StreamItem, StreamFailure>;

// The provider's SSE as CustomStreamWrapper hands it to the generator, one chunk per event
pub(crate) struct UpstreamItems {
    pub(crate) upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    pub(crate) model: String,
    pub(crate) include_usage: bool,
    pub(crate) executor: Arc<ChatExecutor>,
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
    Done,
    Failed(StreamFailure),
}

// the generator writes its own [DONE], so the provider's never becomes an item
pub(crate) fn upstream_items(source: UpstreamItems, deployment: &ChatDeployment) -> ItemStream {
    let billing = StreamBilling {
        pricing: None,
        records: Vec::new(),
    };
    relay(source, deployment, billing)
}

pub(crate) fn priced_items(
    source: UpstreamItems,
    deployment: &ChatDeployment,
    server: Arc<ServerState>,
    request: &ChatRequest,
    selected: Option<usize>,
) -> ItemStream {
    let Some(slot) = selected else {
        return upstream_items(source, deployment);
    };
    let params = transcode(&merged_request(deployment, request)).unwrap_or_else(|error| {
        tracing::warn!(%error, "cannot merge streamed chat billing options");
        source.end.request_data.clone()
    });
    let billing = StreamBilling {
        pricing: Some((server, slot, params)),
        records: Vec::new(),
    };
    relay(source, deployment, billing)
}

fn relay(source: UpstreamItems, deployment: &ChatDeployment, billing: StreamBilling) -> ItemStream {
    let mut reader = Reader {
        remaining: source.executor.client.limits.body_bytes,
        source,
        origin: Origin::from(deployment),
        parser: SseParser::default(),
        billing,
    };
    async_stream::stream! {
        loop {
            let read = reader.read().await;
            let UpstreamItems { end, hidden, model, .. } = &reader.source;
            // only a failed read ends on an error, and the wrapper logs it before the generator sees it
            if let Some(Err(failure)) = read.items.last() {
                if reader.billing.pricing.is_some()
                    && let Some(body) = Box::pin(reader.billing.finish(end, hidden, model)).await
                {
                    let _logged = reader.logged_chunk(body);
                }
                Box::pin(fail_stream(&reader.source.end, failure)).await;
            }
            for item in read.items {
                if !matches!(&item, Ok(StreamItem::Chunk(chunk)) if is_usage_artifact(chunk)) {
                    yield item;
                }
            }
            match read.ending {
                Ending::Open => {}
                Ending::Finished => {
                    if let Some(body) = Box::pin(reader.billing.finish(end, hidden, model)).await {
                        let item = reader.logged_chunk(body);
                        if reader.source.include_usage {
                            yield Ok(item);
                        }
                    }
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
    billing: StreamBilling,
    remaining: usize,
}

impl Reader {
    async fn read(&mut self) -> Read {
        let events = match self.source.upstream.next().await {
            Some(Ok(bytes)) => match self.parser.push(&bytes) {
                Ok(events) => events,
                Err(error) => return failed_read(&error),
            },
            Some(Err(error)) => return failed_read(&error),
            None => {
                let rest = self.parser.finish();
                let last = self.decoded(rest);
                let ending = match last.ending {
                    Ending::Open | Ending::Finished => Ending::Finished,
                    Ending::Failed => Ending::Failed,
                };
                return Read {
                    items: last.items,
                    ending,
                };
            }
        };
        self.decoded(events)
    }

    fn decoded(&mut self, events: Vec<Vec<u8>>) -> Read {
        let mut items = Vec::with_capacity(events.len());
        for event in events {
            match self.decode(&event) {
                Decoded::Chunk(body) => items.push(Ok(self.logged_chunk(body))),
                Decoded::Skipped => {}
                Decoded::Done => {
                    return Read {
                        items,
                        ending: Ending::Finished,
                    };
                }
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
        if event == b"[DONE]" {
            return Decoded::Done;
        }
        let source = &self.source;
        let redactor = Some(&source.executor.redactor);
        let sanitized = match Event::decode(event, &source.model, &self.origin, redactor) {
            Ok(Event::Chunk(bytes)) => bytes,
            Ok(Event::Failed(envelope)) => return Decoded::Failed(provider_failure(&envelope)),
            Err(error) => return Decoded::Failed(relay_failure(&error)),
        };
        // A provider can split usage over several frames. Only the completed usage goes to the client.
        let Some(left) = self.remaining.checked_sub(sanitized.len()) else {
            return Decoded::Failed(relay_failure(&"chat stream exceeded the body limit"));
        };
        self.remaining = left;
        match serde_json::from_slice(&sanitized) {
            Ok(chunk) => self.billing.records.push(chunk),
            Err(error) => return Decoded::Failed(relay_failure(&error)),
        }
        match client_frame(&sanitized, &source.model, false, &self.origin) {
            Ok(Some(Json::Object(body))) => Decoded::Chunk(body),
            Ok(
                Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
                | None,
            ) => Decoded::Skipped,
            Err(error) => Decoded::Failed(relay_failure(&error)),
        }
    }

    fn logged_chunk(&self, body: JsonObject) -> StreamItem {
        self.source
            .end
            .log
            .stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .chunks
            .push(body.clone());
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
