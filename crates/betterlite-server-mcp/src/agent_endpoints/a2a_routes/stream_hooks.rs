use std::sync::Arc;

use axum::http::request::Parts;
use betterlite_core::agents::json::AgentJson;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_proxy::agent_endpoints::a2a_stream::error::{
    MessageError, StreamError, StreamFailure,
};
use betterlite_proxy::agent_endpoints::a2a_stream::ports::{
    HookedStream, JsonStream, MessageStream, StreamHooks, StreamOpen, UpstreamAgentStream,
};
use betterlite_redact::secret::Redactor;
use betterlite_server_base::stream_chunks::{ChunkKind, StreamChunk, StreamItem};
use betterlite_server_management::shared_stream::call::{SharedCall, SharedSource, StreamAbort};
use betterlite_server_management::shared_stream::framing::ChunkFraming;
use betterlite_server_management::shared_stream::generator::SharedStreamGenerator;
use betterlite_server_management::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, StreamFailure as GeneratorFailure,
    StreamHooks as GeneratorHooks,
};
use bytes::Bytes;
use futures_util::{StreamExt as _, TryStreamExt as _};
use tokio::sync::OnceCell;

pub struct FramedMessages<Source> {
    pub source: Source,
    pub redactor: Arc<Redactor>,
}

impl<Source: MessageStream> UpstreamAgentStream for FramedMessages<Source> {
    fn stream(&self, open: StreamOpen) -> JsonStream {
        let redactor = Arc::clone(&self.redactor);
        self.source
            .messages(open)
            .map_err(move |error| match error {
                MessageError::Agent(call) => StreamError::Agent(call),
                // The generator logs failures before its own redaction pass. Only the public frame can cross this boundary.
                MessageError::Bridge(bridge) => StreamError::Framed(StreamFailure::Failed {
                    message: redactor.redact_internal_details(&bridge.to_string()),
                }),
            })
            .boxed()
    }
}

// One A2A stream's side of async_streaming_data_generator: B4789's serve() takes no request, so this holds it
pub struct A2aStreamHooks<Key, H> {
    pub generator: Arc<SharedStreamGenerator<Key, H>>,
    pub key: Key,
    pub request_data: JsonObject,
    pub parts: Parts,
}

// Only serve enters the generator. A prebuilt invalid-params frame leaves this request extension empty.
#[derive(Clone)]
pub struct StreamKey<Key>(pub Arc<OnceCell<Key>>);

// What the A2A serializers hand back: an event to relay, or the exception message both error serializers read
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum A2aOut {
    Event(AgentJson),
    Failed(String),
}

// The A2A chunk serializers frame nothing themselves, so a chunk goes back to the event it came from
#[derive(Debug, Clone, Copy)]
pub struct A2aFraming;

impl ChunkFraming for A2aFraming {
    type Out = A2aOut;

    fn frame_chunk(&mut self, item: StreamItem) -> Result<A2aOut, StreamAbort> {
        let event = match item {
            StreamItem::Chunk(chunk) => {
                serde_json::to_value(chunk.body).map_err(|source| StreamAbort {
                    status: 500,
                    detail: source.to_string(),
                })?
            }
            StreamItem::Text(text) => AgentJson::String(text),
            StreamItem::Bytes(bytes) => serde_json::from_slice(&bytes)
                .unwrap_or_else(|_not_json| AgentJson::String(decode_replacing_invalid(&bytes))),
        };
        Ok(A2aOut::Event(event))
    }

    fn frame_tail(&mut self) -> Option<A2aOut> {
        None
    }

    fn frame_failure(&mut self, error: &ProxyException) -> Result<A2aOut, StreamAbort> {
        Ok(A2aOut::Failed(error.message.clone()))
    }
}

impl<Key, H> StreamHooks for A2aStreamHooks<Key, H>
where
    Key: Clone + Send + Sync + 'static,
    H: GeneratorHooks<Key> + 'static,
{
    fn serve(&self, events: JsonStream) -> HookedStream {
        if let Some(stream) = self.parts.extensions.get::<StreamKey<Key>>() {
            let _stored = stream.0.set(self.key.clone());
        }
        let call = SharedCall {
            source: SharedSource {
                items: events.map(stream_item).boxed(),
                snapshot: None,
                buffered: None,
            },
            key: self.key.clone(),
            request_data: self.request_data.clone(),
            request: Some(self.parts.clone()),
        };
        self.generator
            .generate(call, A2aFraming)
            .map(|framed| match framed {
                Ok(A2aOut::Event(event)) => Ok(event),
                Ok(A2aOut::Failed(message)) => Err(StreamFailure::Failed { message }),
                Err(abort) => Err(StreamFailure::Rejected {
                    status: abort.status,
                    detail: abort.detail,
                }),
            })
            .boxed()
    }
}

// an object is a plain chunk, a string is text, and any other value travels as the bytes of its JSON
fn stream_item(event: Result<AgentJson, StreamError>) -> Result<StreamItem, GeneratorFailure> {
    match event {
        Ok(AgentJson::Object(fields)) => serde_json::from_value(AgentJson::Object(fields))
            .map(|body| {
                StreamItem::Chunk(StreamChunk {
                    body,
                    kind: ChunkKind::Plain,
                    hidden: JsonObject::new(),
                })
            })
            .map_err(|source| other_failure(source.to_string())),
        Ok(AgentJson::String(text)) => Ok(StreamItem::Text(text)),
        Ok(value) => Ok(StreamItem::Bytes(Bytes::from(value.to_string()))),
        Err(StreamError::Framed(StreamFailure::Failed { message })) => Err(other_failure(message)),
        Err(error) => Err(other_failure(error.to_string())),
    }
}

const fn other_failure(message: String) -> GeneratorFailure {
    GeneratorFailure {
        message,
        error_type: FailureType::Missing,
        param: FailureParam::Missing,
        status_code: None,
        code: None,
        body: None,
        kind: FailureKind::Other,
    }
}
