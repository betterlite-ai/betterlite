use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use betterlite_cache::cache_key::value::KeyObject;
use betterlite_cache::configuration::cache::Cache;
use betterlite_cache::embedding_merge::cached::{CachedLookup, process_cached_embeddings};
use betterlite_cache::handler::call_types::call_type_supported;
use betterlite_cache::handler::embedding::input_items;
use betterlite_cache::handler::kwargs::request_stream;
use betterlite_cache::handler::retrieve::{
    AsyncSupport, CacheSource, ReplacedRead, Retrieval, retrieve_from_cache,
};
use betterlite_cache::handler::state::CachingHandler;
use betterlite_cache::replay::{CacheHit, ReplayRequest, Replayed, replay_cached_result};
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::types::embedding::CachedEmbedding;
use betterlite_cache::write_completion::request::add_parent_otel_span;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_cache::write_completion::store::{
    CacheContext, StoreRequest, WriteContext, store_response,
};
use betterlite_cache::write_completion::stream::add_async_streaming_to_cache;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_core::caching::hit_callbacks::context::{CacheHitContext, record_cache_hit_context};
use betterlite_core::caching::lookup::eligibility::async_cache_enabled;
use betterlite_core::caching::lookup::json::{cache_value_json, key_value_json, kwargs_json};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::embedding::EmbeddingInput;
use betterlite_server_ops::cache_routes::test_write::{ErrorLogger, SilentConsole};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use chrono::{DateTime, Utc};
use futures_util::FutureExt as _;
use uuid::Uuid;

use super::assembled::CollectedChunks;
use super::embedding::EmbeddingHits;
use super::facade::StepCache;
use super::replay::{AnswerShape, CachedAnswer, GatewayReplay};
use super::step::epoch_now;
use super::{Found, ResponseCacheError};

// the answer a replayed hit sends; B4302 leaves a Messages dict as it was stored, so it is sent as stored
fn replayed_answer(replayed: Replayed<CachedAnswer>) -> Option<CachedAnswer> {
    match replayed {
        Replayed::Response(_, answer)
        | Replayed::Transcription(answer)
        | Replayed::Responses(answer)
        | Replayed::Stream(answer)
        | Replayed::ResponsesStream(answer)
        | Replayed::MessagesStream(answer) => Some(answer),
        Replayed::Unchanged(stored) => match cache_value_json(&stored) {
            Json::Object(body) => Some(CachedAnswer {
                shape: AnswerShape::Body(body),
                hidden: JsonObject::new(),
            }),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        },
    }
}

// one wrapper call's LLMCachingHandler over the cache the slot held when the call began
pub(crate) struct CacheAttempt {
    pub(crate) cache: Arc<Cache>,
    pub(crate) facade: Arc<StepCache>,
    pub(crate) handler: CachingHandler,
    pub(crate) call_type: CachingSupportedCallType,
    pub(crate) model: String,
    pub(crate) kwargs: KeyObject,
    pub(crate) started: DateTime<Utc>,
    pub(crate) writes: Arc<CacheWriteTracker>,
    pub(crate) counter: Arc<CollectedCounter>,
    pub(crate) logging: Option<Arc<Mutex<LoggingState>>>,
    // the read a hook put on this cache object, which stands in for its own async read
    pub(crate) replaced_read: Option<Arc<dyn ReplacedRead>>,
}

impl CacheAttempt {
    // a lookup that fails is logged and the call goes upstream, as _async_get_cache's caller does
    pub(crate) async fn found(&mut self) -> Found {
        match self.lookup().boxed().await {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(%error, "the response cache lookup failed");
                Found::Skipped
            }
        }
    }

    // _async_get_cache: the eligibility checks, then one read for the request, or one per embedding input
    async fn lookup(&mut self) -> Result<Found, ResponseCacheError> {
        if !async_cache_enabled(&self.kwargs, true)? {
            return Ok(Found::Skipped);
        }
        let supported = Some(self.cache.supported_call_types.as_slice());
        if !call_type_supported(&self.handler.original_function.name, supported) {
            return Ok(Found::Skipped);
        }
        let mut kwargs = self.kwargs.clone();
        add_parent_otel_span(&mut kwargs);
        let source = CacheSource {
            cache: self.facade.as_ref(),
            async_support: AsyncSupport::Supported,
            replaced_read: self.replaced_read.as_deref(),
        };
        let read_started = Instant::now();
        let call_type = self.call_type;
        let retrieval =
            retrieve_from_cache(&mut self.handler, Some(&source), call_type, &kwargs, &[]).await?;
        let read = read_started.elapsed();
        match retrieval {
            Retrieval::Miss => Ok(Found::Miss),
            Retrieval::Hit(value) => self.hit(value, read),
            Retrieval::Embeddings(entries) => self.embeddings(&entries).await,
        }
    }

    // a full hit: the stored dict converted for the route and the hit recorded on the call's logging object
    fn hit(&self, value: CacheValue, read: Duration) -> Result<Found, ResponseCacheError> {
        // get_llm_provider on the deployment model: the prefix names the provider
        let (provider, model) = match self.model.split_once('/') {
            Some((prefix, name)) => (Some(prefix), name),
            None => (None, self.model.as_str()),
        };
        let elapsed = Utc::now()
            .signed_duration_since(self.started)
            .to_std()
            .unwrap_or_default();
        let replay = ReplayRequest {
            stream: request_stream(&self.handler.request_kwargs)?,
            converted_stream_requested: false,
            agentic_loop_depth: 0,
            model,
            custom_llm_provider: None,
            elapsed,
        };
        let cached_result = cache_value_json(&value);
        let stored = CacheHit::Stored(value);
        let replayed = replay_cached_result(stored, self.call_type, &replay, &GatewayReplay)?;
        // a cached value that is not a response object is nothing the routes can send, so the call goes upstream
        let Some(answer) = replayed_answer(replayed) else {
            return Ok(Found::Miss);
        };
        self.record_hit(provider, model, read, &cached_result)?;
        Ok(Found::Hit {
            answer,
            cache_key: self.handler.preset_cache_key.clone(),
        })
    }

    // _update_litellm_logging_obj_environment on the pre-call's logging object, which the route's success log reads
    fn record_hit(
        &self,
        provider: Option<&str>,
        model: &str,
        read: Duration,
        cached_result: &Json,
    ) -> Result<(), ResponseCacheError> {
        let Some(logging) = &self.logging else {
            return Ok(());
        };
        let logged = kwargs_json(&self.handler.request_kwargs);
        // float_arithmetic is denied; a fused multiply-add computes seconds * 1000
        let read_ms = read.as_secs_f64().mul_add(1000.0_f64, 0.0_f64);
        let hit = CacheHitContext {
            model,
            custom_llm_provider: provider,
            preset_cache_key: self.handler.preset_cache_key.as_deref(),
            cache_duration_ms: Some(read_ms),
            kwargs: &logged,
            cached_result,
            is_async: true,
            is_embedding: false,
        };
        let mut state = logging.lock().unwrap_or_else(PoisonError::into_inner);
        record_cache_hit_context(&mut state, &hit)?;
        Ok(())
    }

    // _process_async_embedding_cached_response: the request's input keeps only the inputs still to send
    async fn embeddings(
        &mut self,
        entries: &[Option<CachedEmbedding>],
    ) -> Result<Found, ResponseCacheError> {
        let services = EmbeddingHits {
            counter: self.counter.as_ref(),
            model: &self.model,
        };
        let lookup = CachedLookup {
            cached_result: entries,
            kwargs: &mut self.handler.request_kwargs,
            model: &self.model,
            start_time: self.started,
        };
        let outcome = process_cached_embeddings(lookup, None, &services).await?;
        // the router sends the remaining inputs as a list, so the request input takes them in that shape
        let remaining = Json::List(
            input_items(&self.handler.request_kwargs)?
                .iter()
                .map(key_value_json)
                .collect(),
        );
        let uncached =
            serde_json::to_value(&remaining).and_then(serde_json::from_value::<EmbeddingInput>)?;
        Ok(Found::Embeddings {
            cached: outcome.response,
            complete: outcome.all_elements_cached,
            uncached,
        })
    }

    // a store that fails is logged; the answer still goes to the client
    pub(crate) fn store(&self, result: &CacheableResult) {
        if let Err(error) = self.write(result, &self.handler.request_kwargs) {
            tracing::warn!(%error, "the answer was not stored in the response cache");
        }
    }

    // async_set_cache under the given kwargs, the lookup's own or a stream writer's copy: the write runs on the tracker and the call returns at once
    pub(crate) fn write(
        &self,
        result: &CacheableResult,
        kwargs: &KeyObject,
    ) -> Result<(), ResponseCacheError> {
        let call = write_call();
        let context = self.write_context(&call);
        let request = StoreRequest {
            result,
            original_function: &self.handler.original_function,
            kwargs,
            args: &[],
        };
        store_response(&context, self.handler.dual_cache.as_ref(), &request)?;
        Ok(())
    }

    // _add_streaming_response_to_cache on every chunk of a missed stream: B4304 buffers them and stores the assembled answer once
    pub(crate) fn stream_chunk(&mut self, chunk: Json) {
        let call = write_call();
        let context = self.write_context(&call);
        let assembler = CollectedChunks {
            counter: self.counter.as_ref(),
        };
        let result = SuccessResult::Chunk(chunk);
        let handler = &mut self.handler;
        let stored =
            add_async_streaming_to_cache(&result, handler, &assembler, epoch_now(), &context);
        if let Err(error) = stored {
            tracing::warn!(%error, "the streamed answer was not stored in the response cache");
        }
    }

    // the held cache, the call types it supports and the tracker the write runs on
    fn write_context<'call>(
        &self,
        call: &'call CallContext<'call>,
    ) -> WriteContext<'call, ErrorLogger, SilentConsole> {
        WriteContext {
            cache: CacheContext {
                cache: Some(Arc::clone(&self.facade)),
                supported_call_types: Some(self.cache.supported_call_types.clone()),
            },
            tracker: Arc::clone(&self.writes),
            call,
        }
    }
}

// a cache write starts its own call context, since it runs past the request
fn write_call() -> CallContext<'static> {
    CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    })
}
