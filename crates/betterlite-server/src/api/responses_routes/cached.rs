use std::sync::{Arc, Mutex, PoisonError};

use axum::response::Response;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_create::bridge::StampedResponse;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;

use super::dispatch::Dispatched;
use crate::api::responses_read_routes::error::internal;
use crate::app::inference::response_cache::Found;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::{AnswerShape, CachedAnswer};
use crate::app::inference::response_cache::step::{AttemptInput, ResponseCacheStep};

// the client decorator's lookup before aresponses: a stored answer to send, or the attempt a miss stores its answer through
pub(super) enum Looked {
    Hit(Box<ResponsesResult>),
    Call(Option<Box<CacheAttempt>>),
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
    // the Responses stream replay and its completed-event write are not wired yet, so a stream goes upstream uncached
    if lookup.streaming {
        return Looked::Call(None);
    }
    let begun = lookup.step.and_then(|step| {
        step.begin(AttemptInput {
            call_type: CachingSupportedCallType::Aresponses,
            deployment: lookup.deployment,
            data: lookup.data,
            logging: Some(Arc::clone(logging)),
        })
    });
    let Some(mut attempt) = begun else {
        return Looked::Call(None);
    };
    let found = attempt.found().await;
    // the store never reads the logging state, and the route needs its only handle back
    attempt.logging = None;
    match found {
        Found::Hit {
            answer:
                CachedAnswer {
                    shape: AnswerShape::Body(body),
                    hidden,
                },
            cache_key,
        } => match hit_result(&body, hidden, cache_key) {
            Ok(created) => Looked::Hit(Box::new(created)),
            Err(error) => {
                tracing::warn!(%error, "the cached Responses answer could not be read");
                Looked::Call(Some(attempt))
            }
        },
        // a replayed stream has no body, and a stream request never looks one up
        Found::Hit { .. } | Found::Skipped | Found::Miss | Found::Embeddings { .. } => {
            Looked::Call(Some(attempt))
        }
    }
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

// aresponses under the client decorator: a hit answers without the provider, and a miss is stored as the call returns, before the route restamps it
pub(super) async fn create(
    looked: Looked,
    dispatched: &Dispatched,
    call: ResponsesCreateCall,
) -> Result<ResponsesResult, DispatchError> {
    let attempt = match looked {
        Looked::Hit(created) => return Ok(*created),
        Looked::Call(attempt) => attempt,
    };
    let answered = dispatched.execute(call).await;
    if let (Some(cache), Ok(ResponsesResult::Responses(stamped))) = (&attempt, &answered) {
        match transcode::<_, Json>(&stamped.response) {
            Ok(body) => cache.store(&CacheableResult::Responses(body)),
            Err(error) => tracing::warn!(%error, "the answer was not stored in the response cache"),
        }
    }
    answered
}
