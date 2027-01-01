use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_handler::async_iterator::InteractionsAsyncIterator;
use betterlite_core::api::responses_handler::error::InteractionsStreamError;
use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::streaming::AsyncStreamingConfig;
use betterlite_interactions::types::json::Object as InteractionObject;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::router_call_contract::GenericStream;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_vertex::studio_interactions::config::GoogleInteractionsConfig;
use bytes::Bytes;
use futures_util::{Stream, StreamExt as _, stream};
use serde::Serialize;

use super::calls::Failure;
use crate::api::responses_routes::provider::bridge::BridgedError;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::google_sdk_call::executors::SourceStream;
use crate::app::inference::router_routing::failure::{class_stream_failure, stream_failure};
use crate::sse_data_generator::types::{ItemStream, StreamFailure};
use crate::stream_chunks::frames::sse_data_frame;
use crate::stream_chunks::serialize::serialize_chunk;
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

// the class a bridged stream ended with, kept beside its text so a router attempt reads the exception the Responses hooks raised
pub(crate) type FailureSlot = Arc<Mutex<Option<ErrorClass>>>;

// what one interaction call answered: its JSON body, or the event frames the client reads, each with the hidden params the headers come from
pub(crate) enum Answer {
    Json {
        body: Object,
        hidden: Object,
    },
    Stream {
        items: ItemStream,
        hidden: Object,
        class: FailureSlot,
    },
}

impl Answer {
    pub(super) fn json<T>(value: &T, params: &InteractionObject) -> Result<Self, Failure>
    where
        T: Serialize,
    {
        let mut body: Object = serde_json::from_value(serde_json::to_value(value)?)?;
        body.remove("_hidden_params");
        let hidden = serde_json::from_value(serde_json::to_value(params)?)?;
        Ok(Self::Json { body, hidden })
    }

    pub(super) fn native(
        iterator: <GoogleInteractionsConfig as AsyncStreamingConfig>::AsyncStream,
    ) -> Result<Self, Failure> {
        let params = &iterator.base.hidden_params;
        let mut hidden = Object::new();
        hidden.insert(
            "api_base".to_owned(),
            serde_json::to_value(&params.api_base)?,
        );
        if let Some(id) = &params.model_id {
            hidden.insert("model_id".to_owned(), JsonValue::from(id.as_str()));
        }
        hidden.insert(
            "additional_headers".to_owned(),
            serde_json::to_value(&params.additional_headers)?,
        );
        Ok(Self::Stream {
            items: frames(iterator.into_stream(), |error| {
                stream_failure(error.to_string())
            }),
            hidden,
            class: FailureSlot::default(),
        })
    }

    pub(super) fn bridged(iterator: InteractionsAsyncIterator<BridgedError>) -> Self {
        let events = stream::unfold(iterator, |mut source| async move {
            let next = source.next_event().await?;
            Some((next, source))
        });
        let class = FailureSlot::default();
        let raised = Arc::clone(&class);
        Self::Stream {
            items: frames(events, move |error| bridged_failure(error, &raised)),
            hidden: Object::new(),
            class,
        }
    }
}

// a provider's error event ends the stream with the status, type and param of the class it maps to; any other failure ends it with its text
fn bridged_failure(
    error: &InteractionsStreamError<BridgedError>,
    slot: &FailureSlot,
) -> StreamFailure {
    let InteractionsStreamError::Upstream(BridgedError::Event(class)) = error else {
        return stream_failure(error.to_string());
    };
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(class.clone());
    class_stream_failure(class)
}

// each chunk as one interaction event the stream generator restamps and frames; the [DONE] frame is its own
fn frames<Source, Chunk, Error, Classify>(source: Source, classify: Classify) -> ItemStream
where
    Source: Stream<Item = Result<Chunk, Error>> + Send + 'static,
    Chunk: Serialize,
    Error: Send + 'static,
    Classify: Fn(&Error) -> StreamFailure + Send + 'static,
{
    source
        .map(move |chunk| {
            let item = chunk.map_err(|error| classify(&error))?;
            let mut body: JsonObject =
                converted(item).map_err(|class| class_stream_failure(&class))?;
            body.shift_remove("_hidden_params");
            Ok(StreamItem::Chunk(StreamChunk {
                body,
                kind: ChunkKind::Event,
                hidden: JsonObject::new(),
            }))
        })
        .boxed()
}

// a routed stream is read as bytes, so each event leaves as its own data frame
pub(super) fn framed(items: ItemStream) -> ItemStream {
    items
        .map(|item| match item {
            Ok(StreamItem::Chunk(chunk)) => Ok(StreamItem::Bytes(Bytes::from(sse_data_frame(
                &serialize_chunk(&chunk),
            )))),
            other => other,
        })
        .boxed()
}

// the frames a router read back as events, so the stream generator restamps and serializes them as it does a direct call's
pub(super) fn events(items: ItemStream) -> ItemStream {
    items
        .map(|item| {
            let Ok(StreamItem::Bytes(frame)) = &item else {
                return item;
            };
            let Some(data) = frame.strip_prefix(b"data: ") else {
                return item;
            };
            match serde_json::from_slice::<JsonObject>(data) {
                Ok(body) => Ok(StreamItem::Chunk(StreamChunk {
                    body,
                    kind: ChunkKind::Event,
                    hidden: JsonObject::new(),
                })),
                Err(_) => item,
            }
        })
        .boxed()
}

// what the router reads of a routed stream: the frames, with a bridged failure's own class when the Responses hooks raised one
pub(crate) struct InteractionStream {
    pub(super) source: SourceStream,
    pub(super) class: FailureSlot,
}

#[async_trait]
impl GenericStream for InteractionStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        match self.source.next_chunk().await {
            Ok(chunk) => Ok(chunk),
            Err(error) => {
                let raised = self
                    .class
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                Err(raised.map_or(error, GenericError::from))
            }
        }
    }

    async fn close(&mut self) {
        self.source.close().await;
    }

    fn hidden_params(&self) -> HiddenParams {
        self.source.hidden_params()
    }

    fn has_buffered_provider_output(&self) -> bool {
        self.source.has_buffered_provider_output()
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        self.source.chunks()
    }

    fn messages(&self) -> Option<Vec<Json>> {
        self.source.messages()
    }

    fn model(&self) -> Option<String> {
        self.source.model()
    }
}
