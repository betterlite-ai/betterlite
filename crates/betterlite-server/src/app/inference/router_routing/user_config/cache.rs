use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::{CallOutcome, ChatStream};
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::{RouterCompletion, RouterCompletionParts};

use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer};
use crate::app::inference::response_cache::step::FormedCall;
use crate::app::inference::response_cache::{Found, cache_step, stored_chat};
use crate::state::ServerState;

// the client decorator around each litellm.acompletion the user router makes, so it runs on the picked deployment's formed kwargs
struct CachedTarget {
    inner: Arc<dyn CallTarget>,
    state: Arc<ServerState>,
    streamed_key: Arc<Mutex<Option<String>>>,
}

// the handler stamps cache_key on a cached stream's hidden params, and the router's stream wrapper takes them over from this seed
struct KeyedMetadata {
    inner: Arc<dyn ResponseMetadataUpdater>,
    streamed_key: Arc<Mutex<Option<String>>>,
}

#[derive(Clone, Copy)]
enum Leg<'caller> {
    Call,
    For(Option<&'caller UserAPIKeyAuth>),
    Retry,
}

// the user router's completion with its attempt target under the cache step; every other part is the router's own
pub(super) fn cached_completion(
    state: &Arc<ServerState>,
    completion: &RouterCompletion,
) -> RouterCompletion {
    let parts = &completion.parts;
    let streamed_key = Arc::new(Mutex::new(None));
    let async_target: Arc<dyn CallTarget> = Arc::new(CachedTarget {
        inner: Arc::clone(&parts.async_target),
        state: Arc::clone(state),
        streamed_key: Arc::clone(&streamed_key),
    });
    let metadata: Arc<dyn ResponseMetadataUpdater> = Arc::new(KeyedMetadata {
        inner: Arc::clone(&parts.metadata),
        streamed_key,
    });
    RouterCompletion {
        parts: Arc::new(RouterCompletionParts {
            api_base: Arc::clone(&parts.api_base),
            routing: Arc::clone(&parts.routing),
            stamps: Arc::clone(&parts.stamps),
            fallbacks: Arc::clone(&parts.fallbacks),
            helpers: Arc::clone(&parts.helpers),
            streams: Arc::clone(&parts.streams),
            reasoning: Arc::clone(&parts.reasoning),
            compaction: Arc::clone(&parts.compaction),
            scheduler: Arc::clone(&parts.scheduler),
            metrics: Arc::clone(&parts.metrics),
            clients: Arc::clone(&parts.clients),
            prompts: Arc::clone(&parts.prompts),
            silent: parts.silent.clone(),
            clock: Arc::clone(&parts.clock),
            metadata,
            bridge: Arc::clone(&parts.bridge),
            async_target,
            sync_target: Arc::clone(&parts.sync_target),
        }),
        settings: Arc::clone(&completion.settings),
        counters: Arc::clone(&completion.counters),
    }
}

#[async_trait]
impl CallTarget for CachedTarget {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.answered(request, logging, Leg::Call).await
    }

    async fn call_for(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        caller: Option<&UserAPIKeyAuth>,
    ) -> Result<CallOutcome, CallError> {
        self.answered(request, logging, Leg::For(caller)).await
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.answered(request, logging, Leg::Retry).await
    }
}

impl CachedTarget {
    // wrapper_async: the lookup on the kwargs the router formed (its caching flag, then the request's), the call only on a miss, then the store
    async fn answered(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        leg: Leg<'_>,
    ) -> Result<CallOutcome, CallError> {
        let mut attempt = self.lookup(&request, logging).await;
        if let Some(lookup) = attempt.as_deref_mut()
            && let Found::Hit { answer, cache_key } = lookup.found().await
            && let Some(outcome) = replayed(answer, cache_key, &self.streamed_key)
        {
            return Ok(outcome);
        }
        let outcome = match leg {
            Leg::Call => self.inner.call(request, logging).await,
            Leg::For(caller) => self.inner.call_for(request, logging, caller).await,
            Leg::Retry => self.inner.retry(request, logging).await,
        }?;
        if let Some(stored) = attempt.as_deref_mut() {
            store(stored, &outcome);
        }
        Ok(outcome)
    }

    async fn lookup(
        &self,
        request: &RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Option<Box<CacheAttempt>> {
        self.state.shared.response_cache.get()?;
        let step = cache_step(&self.state.shared.chat_calls.1, &self.state).await?;
        step.begin_formed(FormedCall {
            call_type: CachingSupportedCallType::Acompletion,
            args: request,
            logging: logging.map(|handle| Arc::clone(&handle.state)),
        })
    }
}

// a stored answer as the provider's own outcome, so the router stamps the picked deployment on it; the body carries the key get_custom_headers reads
fn replayed(
    answer: CachedAnswer,
    cache_key: Option<String>,
    streamed_key: &Mutex<Option<String>>,
) -> Option<CallOutcome> {
    match answer.shape {
        AnswerShape::Body(mut body) => {
            let mut hidden = answer.hidden;
            hidden.extend(cache_key.map(|key| (String::from("cache_key"), Json::Text(key))));
            body.insert(String::from("_hidden_params"), Json::Object(hidden));
            Some(CallOutcome::Response(Json::Object(body)))
        }
        AnswerShape::Chunks(chunks) => {
            *streamed_key.lock().unwrap_or_else(PoisonError::into_inner) = cache_key;
            Some(CallOutcome::ChatStream(ChatStream {
                model_response: Json::List(chunks.into_iter().map(Json::Object).collect()),
                json_mode: false,
                converted_from_mock: false,
                additional_headers: AdditionalHeaders::new(),
            }))
        }
        // only an Anthropic Messages call replays stored events
        AnswerShape::Events(_) => None,
    }
}

#[async_trait]
impl ResponseMetadataUpdater for KeyedMetadata {
    async fn update(&self, mut hidden: Option<&mut JsonObject>, update: MetadataUpdate<'_>) {
        let streamed = self
            .streamed_key
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let (Some(fields), Some(key)) = (hidden.as_deref_mut(), streamed) {
            fields.insert(String::from("cache_key"), Json::Text(key));
        }
        self.inner.update(hidden, update).await;
    }
}

// the attempt target hands back a drained stream, so each chunk goes to the stream writer that stores the assembled answer
fn store(attempt: &mut CacheAttempt, outcome: &CallOutcome) {
    match outcome {
        CallOutcome::Response(Json::Object(body)) => attempt.store(&stored_chat(body.clone())),
        CallOutcome::ChatStream(stream) => {
            if let Json::List(chunks) = &stream.model_response {
                for chunk in chunks {
                    attempt.stream_chunk(chunk.clone());
                }
            }
        }
        CallOutcome::Response(
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
        )
        | CallOutcome::ResponsesStream(_) => {}
    }
}
