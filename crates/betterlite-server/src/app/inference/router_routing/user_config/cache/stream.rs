use std::mem;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use betterlite_core::caching::lookup::json::key_value_json;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router_ports::completion_ports::stream_codec::{Chunks, Live, stream_items};
use betterlite_sdk::call_setup::correlation::ChatStream;
use betterlite_tokenizer::count::Counter;
use futures_util::StreamExt as _;
use opentelemetry::{Context, context::FutureExt as _};

use super::{CacheAttempt, UserCache};
use crate::app::inference::chat_stream::end_of_stream::{StreamEnd, finish_stream};
use crate::app::inference::chat_stream::logged_request;
use crate::app::inference::chat_stream::logging::ChatRequestLogging;
use crate::app::inference::chat_stream::snapshot::ChunkLog;
use crate::app::inference::router_routing::completion::FirstRead;
use crate::sse_data_generator::types::{CollectedStream, ItemStream};
use crate::state::ServerState;

// The HTTP relay already collects the stream. Only the attempt that reaches EOF hands it a write.
#[derive(Default)]
pub(crate) struct Completed(Mutex<Option<Box<CacheAttempt>>>);

impl Completed {
    pub(crate) fn relay(source: Option<ItemStream>) -> (Option<ItemStream>, Arc<Self>) {
        let completed = Arc::<Self>::default();
        let scoped = source.map(|items| {
            let context = Context::current_with_value(Arc::clone(&completed));
            items.with_context(context).boxed()
        });
        (scoped, completed)
    }

    pub(crate) fn apply(&self, end: &mut StreamEnd) {
        let Some(cache) = self.0.lock().unwrap_or_else(PoisonError::into_inner).take() else {
            return;
        };
        end.log
            .stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .messages = prompt(&cache);
        end.cache = Some(cache);
    }
}

fn prompt(cache: &CacheAttempt) -> Option<Vec<Json>> {
    match key_value_json(cache.kwargs.get("messages")?) {
        Json::List(messages) => Some(messages),
        Json::Null | Json::Text(_) | Json::Bool(_) | Json::Number(_) | Json::Object(_) => None,
    }
}

pub(super) fn capture(
    chat: &mut ChatStream,
    cache: Box<CacheAttempt>,
    counter: &Arc<Counter>,
    now: fn() -> SystemTime,
) {
    let context = Context::current();
    let (Some(slot), Some(UserCache(state))) = (context.get::<Live>(), context.get::<UserCache>())
    else {
        return;
    };
    // A mirror must leave success logging to the consumer when no buffered answer remains.
    let response = mem::replace(&mut chat.model_response, Json::Null);
    let items = stream_items(response, &context);
    let tracking = Tracking {
        cache,
        server: Arc::clone(state),
        tokens: Arc::clone(counter),
        now,
    };
    *slot.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(tracking.follow(items));
}

struct Tracking {
    cache: Box<CacheAttempt>,
    server: Arc<ServerState>,
    tokens: Arc<Counter>,
    now: fn() -> SystemTime,
}

impl Tracking {
    fn follow(self, mut items: Chunks) -> Chunks {
        async_stream::stream! {
            let direct = Context::current().get::<FirstRead>().is_none()
                && Context::current().get::<Arc<Completed>>().is_none();
            let mut chunks = Vec::new();
            while let Some(item) = items.next().await {
                if let Ok(Json::Object(body)) = &item {
                    if direct {
                        chunks.push(body.clone());
                    }
                } else {
                    yield item;
                    return;
                }
                yield item;
            }
            if let Some(done) = Context::current().get::<Arc<Completed>>() {
                *done.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(self.cache);
                return;
            }
            if direct && !chunks.is_empty() {
                self.finish_direct(chunks).await;
            }
        }
        .boxed()
    }

    fn logging(&self) -> Option<Arc<ChatRequestLogging>> {
        let parking = Some((Arc::clone(&self.tokens), None));
        let logged = logged_request(&self.server, self.cache.logging.as_ref(), parking)
            .inspect_err(
                |error| tracing::warn!(%error, "the streamed response could not be cached"),
            )
            .ok()??;
        Some(Arc::new(ChatRequestLogging {
            logged: Some(logged),
            tracker: self.server.shared.http.tracker.clone(),
            now: self.now,
        }))
    }

    // Mirrors and other direct router consumers drain their own stream without an HTTP relay.
    async fn finish_direct(self, chunks: Vec<JsonObject>) {
        let Some(logging) = self.logging() else {
            return;
        };
        let collected = CollectedStream {
            chunks,
            messages: prompt(&self.cache),
            model: Some(self.cache.model.clone()),
        };
        let end = StreamEnd {
            tracker: logging.tracker.clone(),
            logging,
            log: ChunkLog {
                stream: Arc::new(Mutex::new(collected)),
            },
            request_data: JsonObject::new(),
            cache: Some(self.cache),
            failure: None,
        };
        finish_stream(&end).await;
    }
}
