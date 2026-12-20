use std::io;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;
use axum::body::Bytes;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_stream_split::errors::StreamFailure as EventFailure;
use betterlite_core::api::response_chat_dispatch::input::StreamStamps;
use betterlite_core::api::response_chat_dispatch::port::{
    ResponsesEventStream, TypedChunkStream as _,
};
use betterlite_core::api::response_chat_dispatch::stream::{StreamConfig, TranslatedStream};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::Object;
use futures_util::{
    StreamExt as _,
    future::{BoxFuture, ready},
    stream::{BoxStream, once},
};

use super::responses::{Call, Capture};
use crate::app::inference::chat_stream::{
    ProxySlotRelease,
    logging::{ChatRequestLogging, LoggedRequest},
};
use crate::data_generator_select::{AsyncDataGenerator, GeneratorInput};
use crate::sse_data_generator::types::{
    ItemStream, SseDataGenerator, StreamCleanup, StreamFailure, StreamSource,
};
use crate::state::{ServerState, logging_wiring::Slot};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};
use crate::stream_cleanup::cleanup::DisconnectCleanup;

type Factory = fn(
    &ServerState,
    Arc<dyn StreamCleanup<UserAPIKeyAuth>>,
) -> BoxFuture<'_, SseDataGenerator<UserAPIKeyAuth>>;

pub(crate) struct CursorGenerator {
    pub(crate) server: Arc<ServerState>,
    pub(crate) capture: Arc<Capture>,
    pub(crate) factory: Factory,
    pub(crate) limits: ApiLimits,
    pub(crate) stamps: StreamStamps,
    pub(crate) now: fn() -> SystemTime,
}

impl CursorGenerator {
    fn translated(
        &self,
        mut source: StreamSource,
        call: &Call,
        provider: &str,
    ) -> Result<StreamSource, io::Error> {
        let hidden = transcode(&source.hidden).map_err(io::Error::other)?;
        let context = Translation {
            model: call.seed.model.clone(),
            provider: provider.to_owned(),
            executor: Arc::clone(&self.server.executor),
        };
        source.items = translate(source.items, context, self.limits, self.stamps, hidden);
        Ok(source)
    }

    fn cleanup(&self, call: &Call) -> Result<DisconnectCleanup<UserAPIKeyAuth>, io::Error> {
        let tracker = self.server.shared.http.tracker.clone();
        let logging = call.logging(&self.server).map_err(io::Error::other)?;
        let wiring = Slot::wiring(&self.server).map_err(io::Error::other)?;
        let logged = LoggedRequest {
            state: Arc::new(Mutex::new(logging)),
            success: Arc::clone(&wiring.success),
            parking: None,
        };
        Ok(DisconnectCleanup {
            logging: Arc::new(ChatRequestLogging {
                logged: Some(logged),
                tracker: tracker.clone(),
                now: self.now,
            }),
            slots: Arc::new(ProxySlotRelease {
                logging: Arc::clone(&self.server.shared.proxy_logging),
                call_id: call.seed.litellm_call_id.clone(),
            }),
            tracker,
            disable_streaming_logging: self.server.config.sections.streaming_logging.disable,
        })
    }
}

impl AsyncDataGenerator<()> for CursorGenerator {
    type Response = StreamSource;
    type Stream = BoxStream<'static, Result<Bytes, io::Error>>;

    fn generate(&self, input: GeneratorInput<StreamSource, ()>) -> Self::Stream {
        let Some(call) = self.capture.call.get() else {
            return once(ready(Err(io::Error::other(
                "missing Responses request context",
            ))))
            .boxed();
        };
        let cleanup = match self.cleanup(call) {
            Ok(cleanup) => cleanup,
            Err(error) => return once(ready(Err(error))).boxed(),
        };
        let provider = input
            .request_data
            .get("custom_llm_provider")
            .and_then(|value| value.as_str())
            .unwrap_or("openai");
        let response = match self.translated(input.response, call, provider) {
            Ok(source) => source,
            Err(error) => return once(ready(Err(error))).boxed(),
        };
        let outgoing = GeneratorInput {
            response,
            key: call.key.clone(),
            request_data: input.request_data,
            request: Some(call.request.clone()),
            responses_stream_errors: false,
        };
        let server = Arc::clone(&self.server);
        let factory = self.factory;
        once(async move {
            let generator = factory(&server, Arc::new(cleanup)).await;
            generator.generate(outgoing)
        })
        .flatten()
        .boxed()
    }
}

pub(super) struct Translation {
    pub(super) model: String,
    pub(super) provider: String,
    pub(super) executor: Arc<ChatExecutor>,
}

struct Events {
    context: Translation,
    failure: Arc<Mutex<Option<StreamFailure>>>,
    items: ItemStream,
    hidden: Object,
}

#[async_trait]
impl ResponsesEventStream for Events {
    async fn next_event(&mut self) -> Option<Result<Vec<u8>, EventFailure>> {
        let item = self.items.next().await?;
        Some(match item {
            Ok(StreamItem::Chunk(chunk)) => {
                if let Some(error) = failure::event(&chunk.body, &self.context) {
                    return Some(Err(failure::record(&self.failure, error)));
                }
                serde_json::to_vec(&chunk.body).map_err(|error| EventFailure::Unclassified {
                    text: error.to_string(),
                })
            }
            Ok(StreamItem::Text(text)) => Ok(text.into_bytes()),
            Ok(StreamItem::Bytes(bytes)) => Ok(bytes.to_vec()),
            Err(error) => Err(failure::record(&self.failure, error)),
        })
    }

    fn hidden_params(&self) -> &Object {
        &self.hidden
    }
}

// Poll the first item inside the generator so keepalives cover even a delayed first delta.
pub(super) fn translate(
    mut items: ItemStream,
    context: Translation,
    limits: ApiLimits,
    stamps: StreamStamps,
    stream_hidden: Object,
) -> ItemStream {
    async_stream::stream! {
        let Some(first) = items.next().await else { return; };
        if matches!(&first, Ok(StreamItem::Chunk(chunk)) if chunk.kind == ChunkKind::ModelFull) {
            yield first;
            while let Some(item) = items.next().await {
                yield item;
            }
            return;
        }
        let model = context.model.clone();
        let failure = Arc::new(Mutex::new(None));
        let source = Events { items: once(ready(first)).chain(items).boxed(), hidden: stream_hidden,
            context, failure: Arc::clone(&failure) };
        let config = StreamConfig { model: &model, provider: "", json_mode: Some(false), limits, stamps };
        let mut chat = TranslatedStream::new(Box::new(source), &config);
        loop {
            match chat.next_chunk().await {
                Ok(Some(value)) => {
                    let Json::Object(mut body) = value else { break; };
                    let hidden = if let Some(Json::Object(fields)) = body.shift_remove("_hidden_params") {
                        fields
                    } else {
                        JsonObject::new()
                    };
                    yield Ok(StreamItem::Chunk(StreamChunk { body, hidden, kind: ChunkKind::ModelStream }));
                }
                Ok(None) => break,
                Err(error) => {
                    yield Err(failure::translated(&failure, error));
                    break;
                }
            }
        }
    }.boxed()
}

mod failure;
mod tests;
