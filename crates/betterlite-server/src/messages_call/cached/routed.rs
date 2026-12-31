use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as SyncMutex, PoisonError, Weak};

use async_trait::async_trait;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_core::api::messages_sse_events::stream::MessagesProviderStream;
use betterlite_core::api::messages_stream_restamp::cache_stream::{
    MessagesStreamCacheError, MessagesStreamCacheWriter,
};
use betterlite_core::api::messages_stream_restamp::replay::CachedMessagesReplay;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};
use betterlite_sdk::router_generic::ports::{MessagesEntry, MessagesEntryCall};
use opentelemetry::{Context, context::FutureExt as _};
use tokio::sync::{Mutex, OnceCell};

use super::{CachedOutcome, answered};
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::step::FormedCall;
use crate::app::inference::response_cache::{CacheStepSlot, cache_step};
use crate::app::inference::sdk_hooks::SdkHooks;
use crate::app::inference::sdk_hooks::routed::{pre_called, settled};
use crate::messages_call::stream_cache::{UnloggedReplay, wraps, writer};
use crate::state::ServerState;

const HIDDEN_PARAMS: &str = "_hidden_params";

// the provider stream B980's writer reads chunks from, shared so its own facts stay readable beside the writer
type SharedProvider = Arc<Mutex<Box<dyn GenericStream>>>;

// B312's anthropic_messages entry with the client decorator around each deployment's call: the SDK deployment hooks and B125's cache step
pub(crate) struct CachedMessagesEntry {
    entry: Arc<dyn MessagesEntry>,
    slot: CacheStepSlot,
    // held weakly, as the router's access and budget checks hold it, so the router keeps no cycle
    state: Weak<ServerState>,
}

impl CachedMessagesEntry {
    pub(crate) fn new<E>(state: &Arc<ServerState>, entry: E) -> Arc<Self>
    where
        E: MessagesEntry + 'static,
    {
        Arc::new(Self {
            entry: Arc::new(entry),
            slot: Arc::new(OnceCell::new()),
            state: Arc::downgrade(state),
        })
    }
}

#[async_trait]
impl MessagesEntry for CachedMessagesEntry {
    async fn with_streaming_fallbacks(
        &self,
        mut call: MessagesEntryCall<'_>,
    ) -> Result<GenericOutcome, GenericError> {
        // a server already gone has no list or cache to read, so the walk runs its own executor
        let Some(state) = self.state.upgrade() else {
            return self.entry.with_streaming_fallbacks(call).await;
        };
        // one read of the SDK callback list per request, so a fallback hop runs the hooks the first attempt ran
        let hooks = SdkHooks::snapshot(&state.sdk_callbacks, &state.shared.proxy_logging)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        // every attempt and fallback hop of the chain calls this executor, so each deployment's kwargs are looked up
        call.executor = Arc::new(CachedMessagesCall {
            executor: call.executor,
            slot: Arc::clone(&self.slot),
            state: Weak::clone(&self.state),
            hooks: Arc::new(hooks),
            active: SyncMutex::default(),
        });
        self.entry.with_streaming_fallbacks(call).await
    }
}

// one deployment's litellm.anthropic_messages call with the kwargs the router formed for it
struct CachedMessagesCall {
    executor: Arc<dyn GenericCallExecutor>,
    slot: CacheStepSlot,
    state: Weak<ServerState>,
    hooks: Arc<SdkHooks>,
    // The fallback walk keeps the old stream alive even after switching providers.
    active: SyncMutex<Weak<AtomicBool>>,
}

// Keep state out of the wire arguments. A copied trace context must not keep the request alive.
#[derive(Clone, Default)]
pub(crate) struct MessagesLog {
    pub(crate) state: Weak<SyncMutex<LoggingState>>,
    pub(crate) superseded: Arc<AtomicBool>,
}

#[async_trait]
impl GenericCallExecutor for CachedMessagesCall {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let superseded = Arc::new(AtomicBool::new(false));
        let previous = mem::replace(
            &mut *self.active.lock().unwrap_or_else(PoisonError::into_inner),
            Arc::downgrade(&superseded),
        );
        if let Some(old) = previous.upgrade() {
            old.store(true, Ordering::Release);
        }
        // the pre-call hooks run before the lookup, so the key is built from the kwargs they leave
        let sent = pre_called(&self.hooks, request).await?;
        let attempt = self.begin(&sent).await;
        let state = sent
            .logging
            .as_ref()
            .map_or_else(Weak::new, |log| Arc::downgrade(&log.state));
        let context = Context::current_with_value(MessagesLog { state, superseded });
        let provider = settled(&self.hooks, self.executor.as_ref(), sent).with_context(context);
        answered(attempt, provider).await
    }
}

impl CachedMessagesCall {
    async fn begin(&self, request: &GenericRequest) -> Option<Box<CacheAttempt>> {
        let state = self.state.upgrade()?;
        let step = cache_step(&self.slot, &state).await?;
        step.begin_formed(FormedCall {
            call_type: CachingSupportedCallType::AnthropicMessages,
            args: &request.args,
            logging: request.logging.as_ref().map(|log| Arc::clone(&log.state)),
        })
    }
}

impl CachedOutcome for GenericOutcome {
    fn message(body: JsonObject, _hidden: JsonObject) -> Result<Self, ResponseRewriteError> {
        Ok(Self::Json(Json::Object(body)))
    }

    fn replay(events: Vec<String>, hidden: JsonObject) -> Result<Self, ResponseRewriteError> {
        Ok(Self::Stream(Box::new(ReplayStream {
            replay: CachedMessagesReplay::new(events, UnloggedReplay),
            hidden,
        })))
    }

    fn stored(self, attempt: Box<CacheAttempt>) -> Self {
        match self {
            Self::Json(Json::Object(body)) => {
                let mut stored = body.clone();
                stored.shift_remove(HIDDEN_PARAMS);
                attempt.store(&CacheableResult::Other(Json::Object(stored)));
                Self::Json(Json::Object(body))
            }
            Self::Stream(stream) if wraps(&attempt) => {
                let provider: SharedProvider = Arc::new(Mutex::new(stream));
                let chunks = ProviderChunks {
                    stream: Arc::clone(&provider),
                };
                Self::Stream(Box::new(WrittenStream {
                    writer: writer(attempt, chunks),
                    provider,
                }))
            }
            other @ (Self::Json(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
            )
            | Self::Stream(_)
            | Self::Bytes(_)
            | Self::Http(_)) => other,
        }
    }
}

// the stored events as the stream B312 wraps, with the hidden params that carry the key
struct ReplayStream {
    replay: CachedMessagesReplay<UnloggedReplay>,
    hidden: HiddenParams,
}

#[async_trait]
impl GenericStream for ReplayStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let Ok(chunk) = self.replay.next_chunk().await;
        Ok(chunk)
    }

    async fn close(&mut self) {}

    fn hidden_params(&self) -> HiddenParams {
        self.hidden.clone()
    }

    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    fn model(&self) -> Option<String> {
        None
    }
}

// the provider stream as the chunks B980's writer reads
struct ProviderChunks {
    stream: SharedProvider,
}

#[async_trait]
impl MessagesProviderStream for ProviderChunks {
    type Error = GenericError;

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let mut stream = self.stream.lock().await;
        stream.next_chunk().await
    }

    async fn aclose(&mut self) -> Option<Result<(), GenericError>> {
        self.stream.lock().await.close().await;
        Some(Ok(()))
    }

    fn buffered_provider_output(&self) -> Option<Json> {
        let stream = self.stream.try_lock().ok()?;
        stream
            .has_buffered_provider_output()
            .then_some(Json::Bool(true))
    }
}

// B980's writer over the provider stream, which B312's stream still asks for the provider's own facts
struct WrittenStream {
    writer: MessagesStreamCacheWriter<ProviderChunks>,
    // only next_chunk and close lock it, and both take this stream mutably, so a read here never finds it locked
    provider: SharedProvider,
}

#[async_trait]
impl GenericStream for WrittenStream {
    // LiteLLM never turns a cache write problem into a stream error, and the write runs after the last chunk
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        match self.writer.next_chunk().await {
            Ok(chunk) => Ok(chunk),
            Err(MessagesStreamCacheError::Stream(error)) => Err(error),
            Err(
                error
                @ (MessagesStreamCacheError::Store(_) | MessagesStreamCacheError::Boundary(_)),
            ) => {
                tracing::warn!(%error, "the stream was not stored in the response cache");
                Ok(None)
            }
        }
    }

    async fn close(&mut self) {
        if let Some(Err(error)) = self.writer.aclose().await {
            tracing::warn!(%error, "the provider stream did not close");
        }
    }

    fn hidden_params(&self) -> HiddenParams {
        self.provider
            .try_lock()
            .map(|stream| stream.hidden_params())
            .unwrap_or_default()
    }

    fn has_buffered_provider_output(&self) -> bool {
        self.writer.has_buffered_provider_output()
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        self.provider.try_lock().ok()?.chunks()
    }

    fn messages(&self) -> Option<Vec<Json>> {
        self.provider.try_lock().ok()?.messages()
    }

    fn model(&self) -> Option<String> {
        self.provider.try_lock().ok()?.model()
    }
}
