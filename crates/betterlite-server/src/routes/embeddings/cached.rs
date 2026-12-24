use std::time::Duration;

use axum::http::HeaderMap;
use betterlite_cache::embedding_merge::response::CachedEmbeddingResponse;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_core::operation::embedding::EmbeddingResult;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::embedding::{
    client_answer, merged_answer, stored_embeddings,
};
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget};
use crate::app::inference::response_cache::{Found, cache_step};
use crate::state::ServerState;

use super::EmbeddingState;

// a complete hit answers without the provider; anything else calls it and keeps what the store and the merge need
pub(super) enum Lookup {
    Answered(EmbeddingResult),
    Call(Option<Pending>),
}

pub(super) struct Pending {
    attempt: Box<CacheAttempt>,
    cached: Option<CachedEmbeddingResponse>,
}

// the client decorator over aembedding, built from the request data the hooks left
pub(super) async fn embedding_attempt(
    state: &EmbeddingState,
    server: &ServerState,
    deployment: &ChatDeployment,
    data: &JsonMap,
) -> Option<Box<CacheAttempt>> {
    let step = cache_step(&state.cache, server).await?;
    step.begin(AttemptInput {
        call_type: CachingSupportedCallType::Aembedding,
        target: CallTarget::Routed(deployment),
        data,
        // the embeddings route logs no success of its own yet, so a hit has no logging object to record on
        logging: None,
    })
}

// one read per input; a partial hit sends only the inputs the cache did not hold
pub(super) async fn looked_up(
    attempt: Option<Box<CacheAttempt>>,
    request: &mut EmbeddingRequest,
) -> Lookup {
    let Some(mut started) = attempt else {
        return Lookup::Call(None);
    };
    match started.found().await {
        Found::Embeddings {
            cached: Some(cached),
            complete: true,
            ..
        } => match client_answer(
            cached.model,
            cached.data.into_iter().flatten().collect(),
            &cached.usage.unwrap_or_default(),
        ) {
            Ok(response) => Lookup::Answered(EmbeddingResult {
                response,
                upstream_headers: HeaderMap::new(),
                upstream_time: Duration::ZERO,
            }),
            Err(error) => {
                tracing::warn!(%error, "the cached embeddings could not answer the call");
                Lookup::Call(None)
            }
        },
        Found::Embeddings {
            cached, uncached, ..
        } => {
            request.input = uncached;
            Lookup::Call(Some(Pending {
                attempt: started,
                cached,
            }))
        }
        Found::Skipped | Found::Miss | Found::Hit { .. } => Lookup::Call(Some(Pending {
            attempt: started,
            cached: None,
        })),
    }
}

// wrapper_async: the provider's answer is stored first, then merged with the cached entries in input order
pub(super) fn finished(pending: Option<Pending>, mut result: EmbeddingResult) -> EmbeddingResult {
    let Some(call) = pending else {
        return result;
    };
    match stored_embeddings(&result.response) {
        Ok(stored) => call.attempt.store(&stored),
        Err(error) => {
            tracing::warn!(%error, "the embeddings were not stored in the response cache");
        }
    }
    let Some(cached) = call.cached else {
        return result;
    };
    match merged_answer(cached, &result.response, call.attempt.started) {
        Ok(merged) => result.response = merged,
        Err(error) => tracing::warn!(%error, "the cached embeddings could not be merged"),
    }
    result
}
