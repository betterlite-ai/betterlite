use std::convert::Infallible;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_core::api::messages_sse_events::stream::MessagesProviderStream;
use betterlite_core::api::messages_stream_restamp::cache_stream::{
    MessagesStreamCacheError, MessagesStreamCacheWriter,
};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};
use betterlite_sdk::router_generic::ports::{ActiveStream, MessagesEntry, MessagesEntryCall};
use tokio::sync::{Mutex, OnceCell};

use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::AnswerShape;
use crate::app::inference::response_cache::step::FormedCall;
use crate::app::inference::response_cache::{CacheStepSlot, Found, cache_step};
use crate::app::inference::sdk_hooks::SdkHooks;
use crate::app::inference::sdk_hooks::routed::{pre_called, settled};
use crate::messages_call::stream_cache::{wraps, writer};
use crate::routes::anthropic_messages::gateway::stream_logging::replay::from_events;
use crate::state::ServerState;

const HIDDEN_PARAMS: &str = "_hidden_params";

// the provider stream B980's writer reads chunks from, shared so its own facts stay readable beside the writer
type SharedProvider = Arc<Mutex<Box<dyn GenericStream>>>;

// B312's anthropic_messages entry with the client decorator around each deployment's call: the SDK deployment hooks and B125's cache step
pub(crate) struct CachedMessagesEntry {
    entry: Arc<dyn MessagesEntry>,
    slot: CacheStepSlot,
    active: Option<Arc<ActiveStream>>,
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
            active: None,
            state: Arc::downgrade(state),
        })
    }
}

#[async_trait]
impl MessagesEntry for CachedMessagesEntry {
    fn bind_streams(&self, active: Arc<ActiveStream>) -> Option<Arc<dyn MessagesEntry>> {
        Some(Arc::new(Self {
            entry: Arc::clone(&self.entry),
            slot: Arc::clone(&self.slot),
            active: Some(active),
            state: Weak::clone(&self.state),
        }))
    }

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
            active: self.active.as_ref().map(Arc::clone),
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
    active: Option<Arc<ActiveStream>>,
}

#[async_trait]
impl GenericCallExecutor for CachedMessagesCall {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        // A replay skips the provider executor and writes cache-hit metadata into the shared logging state.
        if let Some(active) = &self.active {
            active.supersede(None);
        }
        // the pre-call hooks run before the lookup, so the key is built from the kwargs they leave
        let sent = pre_called(&self.hooks, request).await?;
        let state = self
            .state
            .upgrade()
            .ok_or_else(|| plain_error("the Messages server is gone"))?;
        let Some((server, mut attempt)) = self.begin(&sent).await else {
            return settled(&state, &self.hooks, self.executor.as_ref(), sent).await;
        };
        if let Found::Hit { answer, cache_key } = attempt.found().await {
            match answer.shape {
                AnswerShape::Body(body) => return Ok(GenericOutcome::Json(Json::Object(body))),
                AnswerShape::Events(events) => {
                    let mut hidden = answer.hidden;
                    if let Some(key) = cache_key {
                        hidden.insert("cache_key".to_owned(), Json::Text(key));
                    }
                    return Ok(GenericOutcome::Stream(Box::new(ReplayStream {
                        replay: from_events(&server, sent, events),
                        hidden,
                    })));
                }
                // A chat chunk list cannot answer a messages request.
                AnswerShape::Chunks(_) => {}
            }
        }
        let outcome = settled(&state, &self.hooks, self.executor.as_ref(), sent).await?;
        Ok(stored(outcome, attempt))
    }
}

impl CachedMessagesCall {
    async fn begin(
        &self,
        request: &GenericRequest,
    ) -> Option<(Arc<ServerState>, Box<CacheAttempt>)> {
        let state = self.state.upgrade()?;
        let step = cache_step(&self.slot, &state).await?;
        let attempt = step.begin_formed(FormedCall {
            call_type: CachingSupportedCallType::AnthropicMessages,
            args: &request.args,
            logging: request.logging.as_ref().map(|log| Arc::clone(&log.state)),
        })?;
        Some((state, attempt))
    }
}

fn stored(outcome: GenericOutcome, attempt: Box<CacheAttempt>) -> GenericOutcome {
    match outcome {
        GenericOutcome::Json(Json::Object(body)) => {
            let mut stored = body.clone();
            stored.shift_remove(HIDDEN_PARAMS);
            attempt.store(&CacheableResult::Other(Json::Object(stored)));
            GenericOutcome::Json(Json::Object(body))
        }
        GenericOutcome::Stream(stream) if wraps(&attempt) => {
            let provider: SharedProvider = Arc::new(Mutex::new(stream));
            let chunks = ProviderChunks {
                stream: Arc::clone(&provider),
            };
            GenericOutcome::Stream(Box::new(WrittenStream {
                writer: writer(attempt, chunks),
                provider,
            }))
        }
        other @ (GenericOutcome::Json(
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
        )
        | GenericOutcome::Stream(_)
        | GenericOutcome::Bytes(_)
        | GenericOutcome::Http(_)) => other,
    }
}

// Both cached and synthesized events have already been encoded before B312 reads them.
pub(crate) struct ReplayStream<Source> {
    pub(crate) replay: Source,
    pub(crate) hidden: HiddenParams,
}

#[async_trait]
impl<Source: MessagesProviderStream<Error = Infallible> + Send> GenericStream
    for ReplayStream<Source>
{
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
