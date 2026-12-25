use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::cache_key::value::KeyObject;
use betterlite_cache::dual_cache::DualCacheSettings;
use betterlite_cache::handler::call_types::call_type_name;
use betterlite_cache::handler::state::{CachingHandler, HandlerDependencies, OriginalFunction};
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use chrono::Utc;

use super::ResponseCacheError;
use super::attempt::CacheAttempt;
use super::facade::slot_facade;
use super::kwargs::{call_kwargs, generic_kwargs};
use crate::proxy_router::handle::RouterHandle;
use crate::shared_ports::cache::ResponseCacheSlot;
use crate::state::ServerState;

// InMemoryCache's max_size_per_item in KiB, for the in-memory tier LiteLLM's handler pairs with a Redis cache
const MEMORY_ITEM_KIB: i64 = 1024;
// the in-memory tier only joins a Redis cache, so it keeps DualCache's own defaults
const DUAL_SETTINGS: DualCacheSettings = DualCacheSettings {
    default_in_memory_ttl: None,
    default_redis_ttl: None,
    batch_cache_expiry: None,
    max_redis_batch_cache_size: 1000,
    redis_delete_chunk_size: 1000,
};

// the client decorator's cache step for one route set: the slot POST /cache/settings swaps, the write tracker and the router's flag
pub(crate) struct ResponseCacheStep {
    slot: Arc<ResponseCacheSlot>,
    writes: Arc<CacheWriteTracker>,
    router: Arc<RouterHandle>,
    memory: Arc<LocalMemoryOps>,
    counter: Arc<CollectedCounter>,
}

// who makes the call: a router attempt on one deployment, or the SDK function a route calls without a router
#[derive(Clone, Copy)]
pub(crate) enum CallTarget<'input> {
    Routed(&'input ChatDeployment),
    Direct { model: &'input str },
}

// what one call hands the step: who makes the call, the request data the hooks left, and the call's logging object
pub(crate) struct AttemptInput<'input> {
    pub(crate) call_type: CachingSupportedCallType,
    pub(crate) target: CallTarget<'input>,
    pub(crate) data: &'input JsonMap,
    pub(crate) logging: Option<Arc<Mutex<LoggingState>>>,
}

pub(crate) fn epoch_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

// how the router hands a call type its kwargs: a deployment attempt names the argument it passes ahead of caching (rerank passes none), the generic attempt forwards the request
enum KwargsShape {
    Chat(Option<&'static str>),
    Generic,
}

// the argument each router attempt passes ahead of caching; Responses and Messages take the generic attempt
const fn kwargs_shape(call_type: CachingSupportedCallType) -> KwargsShape {
    match call_type {
        CachingSupportedCallType::Aembedding | CachingSupportedCallType::Embedding => {
            KwargsShape::Chat(Some("input"))
        }
        CachingSupportedCallType::AtextCompletion | CachingSupportedCallType::TextCompletion => {
            KwargsShape::Chat(Some("prompt"))
        }
        CachingSupportedCallType::Atranscription | CachingSupportedCallType::Transcription => {
            KwargsShape::Chat(Some("file"))
        }
        CachingSupportedCallType::Arerank | CachingSupportedCallType::Rerank => {
            KwargsShape::Chat(None)
        }
        CachingSupportedCallType::Completion | CachingSupportedCallType::Acompletion => {
            KwargsShape::Chat(Some("messages"))
        }
        CachingSupportedCallType::Responses
        | CachingSupportedCallType::Aresponses
        | CachingSupportedCallType::AnthropicMessages
        | CachingSupportedCallType::AanthropicMessages => KwargsShape::Generic,
    }
}

fn attempt_kwargs(
    deployment: &ChatDeployment,
    input: &AttemptInput<'_>,
    cache_responses: bool,
) -> Result<KeyObject, serde_json::Error> {
    match kwargs_shape(input.call_type) {
        KwargsShape::Chat(prompt) => call_kwargs(deployment, input.data, prompt, cache_responses),
        KwargsShape::Generic => generic_kwargs(deployment, input.data, None, cache_responses),
    }
}

impl ResponseCacheStep {
    pub(crate) fn new(state: &ServerState) -> Result<Self, ResponseCacheError> {
        let memory = LocalMemoryOps::new(MEMORY_ITEM_KIB, Arc::new(epoch_now))
            .map_err(|source| ResponseCacheError::Memory { source })?;
        let counter = CollectedCounter::bundled().ok_or(ResponseCacheError::Counter)?;
        Ok(Self {
            slot: Arc::clone(&state.shared.response_cache),
            writes: Arc::clone(&state.shared.cache_writes),
            router: Arc::clone(&state.shared.router),
            memory: Arc::new(memory),
            counter: Arc::new(counter),
        })
    }

    // a call that cannot be keyed goes upstream uncached, the way LiteLLM logs a failed cache read and calls on
    pub(crate) fn begin(&self, input: AttemptInput<'_>) -> Option<Box<CacheAttempt>> {
        match self.attempt(input) {
            Ok(attempt) => attempt,
            Err(error) => {
                tracing::warn!(%error, "the response cache lookup was skipped");
                None
            }
        }
    }

    // the slot is read on every call, since POST /cache/settings replaces the cache while the server runs
    fn attempt(
        &self,
        input: AttemptInput<'_>,
    ) -> Result<Option<Box<CacheAttempt>>, ResponseCacheError> {
        let Some(cache) = self.slot.get() else {
            return Ok(None);
        };
        let facade = slot_facade(&cache).map_err(|source| ResponseCacheError::Facade { source })?;
        let (model, kwargs) = self.kwargs_for(&input)?;
        let dependencies = HandlerDependencies {
            original_function: OriginalFunction {
                name: call_type_name(input.call_type).to_owned(),
                parameters: Vec::new(),
            },
            start_time: epoch_now(),
            // the slot owns its Redis cache, so reads go to it alone instead of a dual cache over it
            redis_cache: None,
            in_memory_cache: Arc::clone(&self.memory),
            dual_settings: DUAL_SETTINGS,
        };
        // batch_redis_requests replaced the read on one cache object, so a later /cache/settings cache reads unreplaced
        let replaced_read = self.slot.replaced_read(&cache);
        Ok(Some(Box::new(CacheAttempt {
            handler: CachingHandler::new(dependencies, kwargs.clone()),
            cache,
            facade: Arc::new(facade),
            call_type: input.call_type,
            model,
            kwargs,
            started: Utc::now(),
            writes: Arc::clone(&self.writes),
            counter: Arc::clone(&self.counter),
            logging: input.logging,
            replaced_read,
        })))
    }

    // the model the hit is replayed for and the kwargs the client decorator reads
    fn kwargs_for(
        &self,
        input: &AttemptInput<'_>,
    ) -> Result<(String, KeyObject), serde_json::Error> {
        match input.target {
            CallTarget::Routed(deployment) => {
                let cache_responses = self
                    .router
                    .get()
                    .is_some_and(|router| router.cache_responses.load(Ordering::SeqCst));
                let routed = attempt_kwargs(deployment, input, cache_responses)?;
                Ok((deployment.litellm_model.clone(), routed))
            }
            // litellm.arerank(**data) without a router: the request data alone, with no caching flag
            CallTarget::Direct { model } => {
                let request = JsonValue::Object(input.data.clone());
                let direct = serde_json::from_value::<KeyObject>(request)?;
                Ok((model.to_owned(), direct))
            }
        }
    }
}
