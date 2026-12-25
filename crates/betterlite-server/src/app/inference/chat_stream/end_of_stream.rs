use std::sync::{Arc, PoisonError};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use tokio_util::task::TaskTracker;

use super::assembly::summed_usage;
use super::logging::ChatRequestLogging;
use super::snapshot::ChunkLog;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::stored_chat;
use crate::sse_data_generator::types::StreamSnapshot as _;
use crate::stream_cleanup::ports::RequestLogging as _;

// What CustomStreamWrapper's _finalize_completed_stream reads once the provider stream has ended
pub(crate) struct StreamEnd {
    pub(crate) logging: Arc<ChatRequestLogging>,
    pub(crate) log: ChunkLog,
    pub(crate) request_data: JsonObject,
    pub(crate) tracker: TaskTracker,
    // _add_streaming_response_to_cache's handler: a miss stores the assembled answer, a hit has none
    pub(crate) cache: Option<Box<CacheAttempt>>,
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

// stream_chunk_builder's answer, which a cache miss stores, or the usage summed from the chunks when it has none or raised
async fn logged_response(end: &StreamEnd) -> JsonObject {
    let collected = end.log.collected();
    let assembled = end
        .logging
        .assemble_partial(
            &end.request_data,
            &collected.chunks,
            collected.messages.as_deref(),
        )
        .await;
    if let (Some(cache), Ok(Some(complete))) = (&end.cache, &assembled) {
        cache.store(&stored_chat(complete.clone()));
    }
    match assembled {
        Ok(Some(complete)) => complete,
        Ok(None) => summed_usage(&collected.chunks),
        Err(error) => {
            tracing::warn!(
                "stream_chunk_builder raised at end-of-stream ({error}); logging best-effort usage from chunks."
            );
            summed_usage(&collected.chunks)
        }
    }
}

mod tests;
