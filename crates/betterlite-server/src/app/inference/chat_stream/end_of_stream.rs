use std::sync::{Arc, PoisonError};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, Utc};
use tokio_util::task::TaskTracker;

use super::assembly::summed_usage;
use super::logging::ChatRequestLogging;
use super::snapshot::ChunkLog;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::stored_chat;
use crate::sse_data_generator::types::{StreamFailure, StreamSnapshot as _};
use crate::stream_cleanup::ports::{CleanupError, RequestLogging as _};

// What CustomStreamWrapper's _finalize_completed_stream reads once the provider stream has ended
pub(crate) struct StreamEnd {
    pub(crate) logging: Arc<ChatRequestLogging>,
    pub(crate) log: ChunkLog,
    pub(crate) request_data: JsonObject,
    pub(crate) tracker: TaskTracker,
    // _add_streaming_response_to_cache's handler: a miss stores the assembled answer, a hit has none
    pub(crate) cache: Option<Box<CacheAttempt>>,
    // the stepped route's failure exit logs an upstream error on the request's state; a bare route has none
    pub(crate) failure: Option<Arc<FailureExit>>,
}

// The assembled stream is parked while post-call guardrails armed a completion, and logged on the tracker otherwise
pub(crate) async fn finish_stream(end: &StreamEnd) {
    let Some(logged) = end.logging.logged.as_ref() else {
        return;
    };
    let response = logged_response(end).await;
    let parked = logged
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .park_assembled(Json::Object(response.clone()), Some(false));
    if parked {
        return;
    }
    let logging = Arc::clone(&end.logging);
    let request_data = end.request_data.clone();
    let _dispatch = end.tracker.spawn(async move {
        if let Err(error) = logging.dispatch_success(&request_data, response).await {
            tracing::warn!("the finished chat stream was not logged: {error}");
        }
    });
}

// _log_stream_failure_and_raise runs before the error reaches the generator, and the generator's stream hooks run post_call_failure_hook
pub(crate) async fn fail_stream(end: &StreamEnd, failure: &StreamFailure) {
    let (Some(exit), Some(logged)) = (end.failure.as_ref(), end.logging.logged.as_ref()) else {
        return;
    };
    // the instant the stream broke, before its partial usage is assembled
    let failed_at = DateTime::<Utc>::from((end.logging.now)()).fixed_offset();
    let partial = partial_response(end).await;
    let state = &logged.state;
    Box::pin(exit.log_stream(state, partial.as_ref(), failure, failed_at)).await;
}

// stream_chunk_builder over the chunks seen so far; nothing is billed when none arrived or the builder raised
async fn partial_response(end: &StreamEnd) -> Option<Json> {
    let (chunks, assembled) = assembled(end).await;
    if chunks.is_empty() {
        return None;
    }
    match assembled {
        Ok(response) => response.map(Json::Object),
        Err(error) => {
            tracing::debug!("could not recover partial usage for interrupted stream: {error}");
            None
        }
    }
}

// stream_chunk_builder's answer, which a cache miss stores, or the usage summed from the chunks when it has none or raised
async fn logged_response(end: &StreamEnd) -> JsonObject {
    let (chunks, assembled) = assembled(end).await;
    if let (Some(cache), Ok(Some(complete))) = (&end.cache, &assembled) {
        cache.store(&stored_chat(complete.clone()));
    }
    match assembled {
        Ok(Some(complete)) => complete,
        Ok(None) => summed_usage(&chunks),
        Err(error) => {
            tracing::warn!(
                "stream_chunk_builder raised at end-of-stream ({error}); logging best-effort usage from chunks."
            );
            summed_usage(&chunks)
        }
    }
}

// litellm.stream_chunk_builder(chunks, messages) over what the wrapper collected so far
async fn assembled(end: &StreamEnd) -> (Vec<JsonObject>, Result<Option<JsonObject>, CleanupError>) {
    let collected = end.log.collected();
    let assembled = end
        .logging
        .assemble_partial(
            &end.request_data,
            &collected.chunks,
            collected.messages.as_deref(),
        )
        .await;
    (collected.chunks, assembled)
}

mod tests;
