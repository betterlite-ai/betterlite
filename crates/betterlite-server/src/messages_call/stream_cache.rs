use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_cache::cache_key::value::KeyObject;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_cache::write_completion::wrap::{ResultKind, StreamCacheHandler, StreamCacheWrap};
// ast-grep-ignore: no-long-names
use betterlite_cache::write_completion::wrap::wrap_streaming_result_for_cache;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_stream_restamp::cache_stream::{
    CacheWriteFailure, MessagesStreamCacheDeps, MessagesStreamCacheSettings,
    MessagesStreamCacheTarget, MessagesStreamCacheWriter,
};
use betterlite_models::decisions::Json;
use uuid::Uuid;

use crate::app::inference::response_cache::attempt::CacheAttempt;

// cache.async_add_cache(payload, **request_kwargs) on the cache the slot held when the call began, with no dual cache over it
struct StreamTarget {
    attempt: Box<CacheAttempt>,
}

#[async_trait]
impl MessagesStreamCacheTarget for StreamTarget {
    async fn add_cached_stream(
        &self,
        payload: Json,
        request_kwargs: KeyObject,
    ) -> Result<(), CacheWriteFailure> {
        let stored = CacheableResult::Other(payload);
        self.attempt
            .write(&stored, &request_kwargs)
            .map_err(|error| CacheWriteFailure {
                message: error.to_string(),
            })
    }
}

// B4304's choice for an async stream: only a wrapped one is stored
pub(super) fn wraps(attempt: &CacheAttempt) -> bool {
    let handler = StreamCacheHandler {
        cache_configured: true,
        supported_call_types: Some(attempt.cache.supported_call_types.as_slice()),
        original_function: &attempt.handler.original_function,
        request_kwargs: &attempt.handler.request_kwargs,
    };
    // ast-grep-ignore: no-long-names
    match wrap_streaming_result_for_cache(ResultKind::AsyncStream, attempt.call_type, &handler) {
        Ok(StreamCacheWrap::Wrap) => true,
        Ok(StreamCacheWrap::PassThrough) => false,
        Err(error) => {
            tracing::warn!(%error, "the stream was not stored in the response cache");
            false
        }
    }
}

// B980's writer over a provider stream, storing through the attempt's cache once the stream ends
pub(super) fn writer<S>(attempt: Box<CacheAttempt>, stream: S) -> MessagesStreamCacheWriter<S> {
    let settings = MessagesStreamCacheSettings {
        original_function: attempt.handler.original_function.clone(),
        supported_call_types: Some(attempt.cache.supported_call_types.clone()),
        request_kwargs: attempt.handler.request_kwargs.clone(),
        preset_cache_key: attempt.handler.preset_cache_key.clone(),
    };
    let tracker = Arc::clone(&attempt.writes);
    let deps = MessagesStreamCacheDeps {
        cache: Some(Arc::new(StreamTarget { attempt })),
        tracker,
        call: CallContext::start(CallInputs {
            now: SystemTime::now,
            id: Uuid::new_v4,
            deadline: None,
            privacy: false,
        }),
        limits: ApiLimits::default(),
    };
    MessagesStreamCacheWriter::new(stream, settings, deps)
}
