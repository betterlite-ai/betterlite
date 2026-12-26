use std::sync::{Arc, Mutex, PoisonError};

use axum::response::Response;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_create::bridge::StampedResponse;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create_http::service::{CreateSynthetic, StreamSetup};
use betterlite_core::caching::lookup::json::kwargs_json;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;

use super::dispatch::Dispatched;
use super::stream::cache::StreamWrite;
use crate::api::responses_read_routes::error::internal;
use crate::app::inference::response_cache::Found;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer};
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget, ResponseCacheStep};
use crate::app::inference::sdk_hooks::SdkHooks;
use crate::app::inference::sdk_hooks::responses::settle;

// CachedResponsesAPIStreamingIterator's custom_llm_provider
pub(super) const CACHED_PROVIDER: &str = "cached_response";

// the client decorator's lookup before aresponses: a stored answer to send, the attempt a miss stores its body through, or the one B926's hook writes a stream through
pub(super) enum Looked {
    // a replayed stream has no hidden params, so every hit carries the key the handler stamped beside it for get_custom_headers
    Hit(Box<ResponsesResult>, Option<String>),
    Call(Option<Box<CacheAttempt>>),
    Stream(Arc<StreamWrite>),
}

// what an answer keeps from the lookup: the write a stream miss's response.completed event goes through, or the key a hit answers with
#[derive(Default)]
pub(super) struct StreamCache {
    pub(super) write: Option<Arc<StreamWrite>>,
    pub(super) key: Option<String>,
}

impl Looked {
    pub(super) fn stream_cache(&self) -> StreamCache {
        match self {
            Self::Hit(_, key) => StreamCache {
                write: None,
                key: key.clone(),
            },
            Self::Stream(write) => StreamCache {
                write: Some(Arc::clone(write)),
                key: None,
            },
            Self::Call(_) => StreamCache::default(),
        }
    }
}

// what one create is looked up under: the route's cache step, the routed deployment and the request data the hooks left
pub(super) struct Lookup<'call> {
    pub(super) step: Option<&'call ResponseCacheStep>,
    pub(super) deployment: &'call ChatDeployment,
    pub(super) data: &'call Object,
    pub(super) streaming: bool,
}

// the hit is recorded on the request's own state, which the route takes back for the dispatch
pub(super) async fn look_up(
    lookup: Lookup<'_>,
    logging: Mutex<LoggingState>,
) -> Result<(Looked, LoggingState), Box<Response>> {
    let shared = Arc::new(logging);
    let looked = find_answer(lookup, &shared).await;
    let Some(owned) = Arc::into_inner(shared) else {
        let kept = internal("the response cache kept the Responses logging state");
        return Err(Box::new(kept));
    };
    let state = owned.into_inner().unwrap_or_else(PoisonError::into_inner);
    Ok((looked, state))
}

async fn find_answer(lookup: Lookup<'_>, logging: &Arc<Mutex<LoggingState>>) -> Looked {
    let begun = lookup.step.and_then(|step| {
        step.begin(AttemptInput {
            call_type: CachingSupportedCallType::Aresponses,
            target: CallTarget::Routed(lookup.deployment),
            data: lookup.data,
            logging: Some(Arc::clone(logging)),
        })
    });
    let Some(mut attempt) = begun else {
        return Looked::Call(None);
    };
    let found = attempt.found().await;
    // the writes never read the logging state, and the route needs its only handle back
    attempt.logging = None;
    // a replayed chat stream has no Responses body to send, so the call goes upstream
    let Found::Hit {
        answer:
            CachedAnswer {
                shape: AnswerShape::Body(body),
                hidden,
            },
        cache_key,
    } = found
    else {
        return missed(attempt, lookup.streaming);
    };
    let replayed = if lookup.streaming {
        stream_hit(&body)
    } else {
        hit_result(&body, hidden, cache_key.clone())
    };
    let looked = replayed.map(|result| Looked::Hit(Box::new(result), cache_key));
    looked.unwrap_or_else(|error| {
        tracing::warn!(%error, "the cached Responses answer could not be read");
        missed(attempt, lookup.streaming)
    })
}

// a stream miss is written by B926's hook on response.completed, so the gateway never stores it a second time
fn missed(attempt: Box<CacheAttempt>, streaming: bool) -> Looked {
    if streaming {
        let kwargs = kwargs_json(&attempt.handler.request_kwargs);
        return Looked::Stream(Arc::new(StreamWrite { attempt, kwargs }));
    }
    Looked::Call(Some(attempt))
}

// the cached ResponsesAPIResponse, with the key the handler stamped for get_custom_headers
fn hit_result(
    body: &JsonObject,
    mut hidden: JsonObject,
    cache_key: Option<String>,
) -> Result<ResponsesResult, ResponseRewriteError> {
    if let Some(key) = cache_key {
        hidden.insert("cache_key".to_owned(), Json::Text(key));
    }
    let response = transcode(body)?;
    let stamped = StampedResponse { response, hidden };
    Ok(ResponsesResult::Responses(Box::new(stamped)))
}

// CachedResponsesAPIStreamingIterator: the stored response streams as its synthetic events, with no request data to estimate from
fn stream_hit(body: &JsonObject) -> Result<ResponsesResult, ResponseRewriteError> {
    let response: ResponsesApiResponse = transcode(body)?;
    let setup = StreamSetup {
        model: response.model.clone().unwrap_or_default(),
        custom_llm_provider: CACHED_PROVIDER.to_owned(),
        litellm_metadata: None,
        request_data: None,
        call_type: Some("aresponses".to_owned()),
    };
    let replayed = CreateSynthetic { setup, response };
    Ok(ResponsesResult::Synthetic(Box::new(replayed)))
}

// aresponses under the client decorator: a hit answers without the provider or the exit hooks, and a body miss is stored after the success hooks, before the route restamps it
pub(super) async fn create(
    looked: Looked,
    dispatched: &Dispatched,
    call: ResponsesCreateCall,
    hooks: &SdkHooks,
    request: &RequestMap,
) -> Result<ResponsesResult, DispatchError> {
    let attempt = match looked {
        Looked::Hit(created, _) => return Ok(*created),
        Looked::Call(attempt) => attempt,
        Looked::Stream(_) => None,
    };
    let answered = settle(hooks, request, dispatched.execute(call).await).await;
    if let (Some(cache), Ok(ResponsesResult::Responses(stamped))) = (&attempt, &answered) {
        match transcode::<_, Json>(&stamped.response) {
            Ok(body) => cache.store(&CacheableResult::Responses(body)),
            Err(error) => tracing::warn!(%error, "the answer was not stored in the response cache"),
        }
    }
    answered
}
