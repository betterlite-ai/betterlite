pub(crate) mod stream;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::replay::{
    CACHED_STREAM_PROVIDER, ReplayConversions as _, ReplayRequest, stream_replay_requested,
};
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_hook_policy::agentic::get_agentic_loop_settings;
use betterlite_core::api::responses_stream_hooks::cache::converted_stream_requested;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::{CallOutcome, ChatStream};
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::ports::StreamWrappers;
use betterlite_sdk::router_completion::types::{RouterStream, StreamTakeover};
use betterlite_sdk::router_completion::{RouterCompletion, RouterCompletionParts};
use opentelemetry::{Context, context::FutureExt as _};
use rust_decimal::Decimal;

use crate::app::inference::completion_target::targets::Attempt;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer, GatewayReplay};
use crate::app::inference::response_cache::step::FormedCall;
use crate::app::inference::response_cache::{Found, cache_step, stored_chat};
use crate::app::inference::sdk_hooks::chat::GatewayContinuation;
use crate::routes::chat::cached::cached_reply;
use crate::state::ServerState;

// A private object travels with this stream until takeover, separately from any wire header.
const REPLAY: &str = "_cached_response";

#[derive(Clone)]
struct UserCache(Arc<ServerState>);

// Each retry and spawned mirror enters the user router's cache scope on its own task.
struct CachedTarget {
    inner: Arc<dyn CallTarget>,
    cache: UserCache,
}

enum Entry<'caller> {
    Call,
    For(Option<&'caller UserAPIKeyAuth>),
    Retry,
}

struct ReplayedStreams {
    inner: Arc<dyn StreamWrappers>,
}

// the user router's completion with its attempt target under the cache step; every other part is the router's own
pub(super) fn cached_completion(
    state: &Arc<ServerState>,
    completion: &RouterCompletion,
) -> RouterCompletion {
    let parts = &completion.parts;
    let async_target: Arc<dyn CallTarget> = Arc::new(CachedTarget {
        inner: Arc::clone(&parts.async_target),
        cache: UserCache(Arc::clone(state)),
    });
    let streams: Arc<dyn StreamWrappers> = Arc::new(ReplayedStreams {
        inner: Arc::clone(&parts.streams),
    });
    RouterCompletion {
        parts: Arc::new(RouterCompletionParts {
            api_base: Arc::clone(&parts.api_base),
            routing: Arc::clone(&parts.routing),
            stamps: Arc::clone(&parts.stamps),
            fallbacks: Arc::clone(&parts.fallbacks),
            helpers: Arc::clone(&parts.helpers),
            streams,
            reasoning: Arc::clone(&parts.reasoning),
            compaction: Arc::clone(&parts.compaction),
            scheduler: Arc::clone(&parts.scheduler),
            metrics: Arc::clone(&parts.metrics),
            clients: Arc::clone(&parts.clients),
            prompts: Arc::clone(&parts.prompts),
            silent: parts.silent.clone(),
            clock: Arc::clone(&parts.clock),
            metadata: Arc::clone(&parts.metadata),
            bridge: Arc::clone(&parts.bridge),
            async_target,
            sync_target: Arc::clone(&parts.sync_target),
        }),
        settings: Arc::clone(&completion.settings),
        counters: Arc::clone(&completion.counters),
    }
}

impl CachedTarget {
    async fn invoke(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        entry: Entry<'_>,
    ) -> Result<CallOutcome, CallError> {
        let operation = match entry {
            Entry::Call => self.inner.call(request, logging),
            Entry::For(caller) => self.inner.call_for(request, logging, caller),
            Entry::Retry => self.inner.retry(request, logging),
        };
        operation
            .with_context(Context::current_with_value(self.cache.clone()))
            .await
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
        self.invoke(request, logging, Entry::Call).await
    }

    async fn call_for(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        caller: Option<&UserAPIKeyAuth>,
    ) -> Result<CallOutcome, CallError> {
        self.invoke(request, logging, Entry::For(caller)).await
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.invoke(request, logging, Entry::Retry).await
    }
}

// wrapper_async keys both lookup and storage on the arguments returned by the deployment hook.
pub(in crate::app::inference) async fn send(
    gateway: &GatewayContinuation,
    request: RequestMap,
    attempt: Attempt,
    now: fn() -> SystemTime,
) -> Result<CallOutcome, CallError> {
    let mut cache = lookup(&request, gateway.logging.as_ref()).await;
    if let Some(active) = cache.as_deref_mut()
        && let Found::Hit { answer, cache_key } = active.found().await
        && let Some(outcome) = replayed(answer, cache_key, &request, &active.model)
    {
        if outcome.is_streaming_response() {
            gateway.sync_stream(true);
        }
        return Ok(outcome);
    }
    let mut outcome = Box::pin(gateway.send(request, attempt)).await?;
    let Some(stored) = cache else {
        return Ok(outcome);
    };
    if let CallOutcome::Response(Json::Object(body)) = &outcome {
        stored.store(&stored_chat(body.clone()));
        return Ok(outcome);
    }
    if let CallOutcome::ChatStream(chat) = &mut outcome {
        stream::capture(chat, stored, &gateway.target.client.calls.counter, now);
    }
    Ok(outcome)
}

async fn lookup(
    request: &RequestMap,
    logging: Option<&LoggingHandle>,
) -> Option<Box<CacheAttempt>> {
    let context = Context::current();
    let UserCache(state) = context.get::<UserCache>()?;
    state.shared.response_cache.get()?;
    let step = cache_step(&state.shared.chat_calls.1, state).await?;
    step.begin_formed(FormedCall {
        call_type: CachingSupportedCallType::Acompletion,
        args: request,
        logging: logging.map(|handle| Arc::clone(&handle.state)),
    })
}

// A deployment hook can buffer the provider call while the outer caller still expects SSE.
fn replay_shape(shape: AnswerShape, request: &RequestMap, model: &str) -> Option<AnswerShape> {
    let converted = converted_stream_requested(request);
    if let AnswerShape::Body(body) = &shape
        && converted
    {
        let settings = get_agentic_loop_settings(request).ok()?;
        let replay = ReplayRequest {
            stream: false,
            converted_stream_requested: converted,
            agentic_loop_depth: u32::try_from(settings.depth).ok()?,
            model,
            custom_llm_provider: None,
            elapsed: Duration::ZERO,
        };
        if stream_replay_requested(&replay) {
            let cached = transcode(body).ok()?;
            return Some(
                GatewayReplay
                    .stream_wrapper(&cached, true, model, CACHED_STREAM_PROVIDER)
                    .ok()?
                    .shape,
            );
        }
    }
    Some(shape)
}

// a stored answer as the provider's own outcome, so the router stamps the picked deployment on it; the body carries the key get_custom_headers reads
fn replayed(
    answer: CachedAnswer,
    cache_key: Option<String>,
    request: &RequestMap,
    model: &str,
) -> Option<CallOutcome> {
    let mut hidden = answer.hidden;
    hidden.extend(cache_key.map(|key| (String::from("cache_key"), Json::Text(key))));
    hidden.insert("response_cost".to_owned(), decimal_json(Decimal::ZERO));
    match replay_shape(answer.shape, request, model)? {
        AnswerShape::Body(mut body) => {
            body.insert(String::from("_hidden_params"), Json::Object(hidden));
            Some(CallOutcome::Response(Json::Object(body)))
        }
        AnswerShape::Chunks(chunks) => {
            let additional_headers =
                AdditionalHeaders::from([(REPLAY.to_owned(), Json::Object(hidden))]);
            Some(CallOutcome::ChatStream(ChatStream {
                model_response: Json::List(chunks.into_iter().map(Json::Object).collect()),
                json_mode: false,
                converted_from_mock: false,
                additional_headers,
            }))
        }
        // only an Anthropic Messages call replays stored events
        AnswerShape::Events(_) => None,
    }
}

// A mirror owns its log and has no HTTP stream consumer to dispatch its cached response.
pub(in crate::app::inference) fn buffered_hit(
    outcome: &CallOutcome,
    handle: &LoggingHandle,
) -> Option<CallOutcome> {
    let CallOutcome::ChatStream(stream) = outcome else {
        return None;
    };
    let Json::Object(params) = stream.additional_headers.get(REPLAY)? else {
        return None;
    };
    cached_reply(&handle.state, params.clone()).map(CallOutcome::Response)
}

impl StreamWrappers for ReplayedStreams {
    fn wrap(&self, mut takeover: Box<StreamTakeover>) -> Box<dyn RouterStream> {
        if let Some(Json::Object(params)) = takeover.stream.additional_headers.shift_remove(REPLAY)
        {
            takeover.provider = Some(CACHED_STREAM_PROVIDER.to_owned());
            takeover.hidden.extend(params);
        }
        self.inner.wrap(takeover)
    }
}
