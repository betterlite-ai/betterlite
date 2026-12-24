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
use betterlite_core::api::messages_sse_events::stream::MessagesProviderStream;
use betterlite_core::api::messages_stream_restamp::cache_stream::{
    CacheWriteFailure, MessagesStreamCacheDeps, MessagesStreamCacheError,
    MessagesStreamCacheSettings, MessagesStreamCacheTarget, MessagesStreamCacheWriter,
};
use betterlite_core::api::messages_stream_restamp::replay::{
    CachedMessagesReplay, CachedStreamLogging,
};
use betterlite_models::decisions::Json;
use bytes::Bytes;
use futures_util::StreamExt as _;
use uuid::Uuid;

use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, ItemStream, StreamFailure,
};
use crate::stream_chunks::StreamItem;
use crate::stream_chunks::frames::sse_data_frame;
use crate::stream_chunks::serialize::serialize_chunk;

// the route's items as the provider stream B980's writer reads; the gateway answers bytes, and a chunk is the frame the generator would send
struct ItemChunks {
    items: ItemStream,
}

#[async_trait]
impl MessagesProviderStream for ItemChunks {
    type Error = StreamFailure;

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StreamFailure> {
        match self.items.next().await {
            Some(Ok(StreamItem::Bytes(bytes))) => Ok(Some(bytes.to_vec())),
            Some(Ok(StreamItem::Text(text))) => Ok(Some(text.into_bytes())),
            Some(Ok(StreamItem::Chunk(chunk))) => {
                Ok(Some(sse_data_frame(&serialize_chunk(&chunk)).into_bytes()))
            }
            Some(Err(failure)) => Err(failure),
            None => Ok(None),
        }
    }
}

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

// the Messages route keeps no logging object at the cache step, as on a stored message, so the replay records nothing on one
struct UnloggedReplay;

impl CachedStreamLogging for UnloggedReplay {
    fn stamp_cache_hit(&self) {}

    fn bill_cached_chunks(&self, _collected_chunks: Vec<Vec<u8>>) {}
}

// B980's CachedAnthropicMessagesStreamIterator: the stored events replayed as the stream's chunks
pub(super) fn replayed(events: Vec<String>) -> SharedSource {
    let mut replay = CachedMessagesReplay::new(events, UnloggedReplay);
    let items = async_stream::stream! {
        while let Ok(Some(chunk)) = replay.next_chunk().await {
            yield Ok(StreamItem::Bytes(Bytes::from(chunk)));
        }
    }
    .boxed();
    SharedSource {
        items,
        snapshot: None,
        buffered: None,
    }
}

// wrapper_async's stream branch: B4304 decides, and a wrapped stream goes through B980's writer, which stores it once when it ends
pub(super) fn written(attempt: Box<CacheAttempt>, source: SharedSource) -> SharedSource {
    let handler = StreamCacheHandler {
        cache_configured: true,
        supported_call_types: Some(attempt.cache.supported_call_types.as_slice()),
        original_function: &attempt.handler.original_function,
        request_kwargs: &attempt.handler.request_kwargs,
    };
    // ast-grep-ignore: no-long-names
    match wrap_streaming_result_for_cache(ResultKind::AsyncStream, attempt.call_type, &handler) {
        Ok(StreamCacheWrap::Wrap) => {}
        Ok(StreamCacheWrap::PassThrough) => return source,
        Err(error) => {
            tracing::warn!(%error, "the stream was not stored in the response cache");
            return source;
        }
    }
    let SharedSource {
        items,
        snapshot,
        buffered,
    } = source;
    SharedSource {
        items: writer_items(writer(attempt, items)),
        snapshot,
        buffered,
    }
}

fn writer(attempt: Box<CacheAttempt>, items: ItemStream) -> MessagesStreamCacheWriter<ItemChunks> {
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
    MessagesStreamCacheWriter::new(ItemChunks { items }, settings, deps)
}

// the writer's chunks go back out as the route's items; a store decision that fails at the end surfaces like a provider failure
fn writer_items(mut writer: MessagesStreamCacheWriter<ItemChunks>) -> ItemStream {
    async_stream::stream! {
        loop {
            match writer.next_chunk().await {
                Ok(Some(chunk)) => yield Ok(StreamItem::Bytes(Bytes::from(chunk))),
                Ok(None) => break,
                Err(MessagesStreamCacheError::Stream(failure)) => {
                    yield Err(failure);
                    break;
                }
                Err(error) => {
                    yield Err(StreamFailure {
                        message: error.to_string(),
                        error_type: FailureType::Missing,
                        param: FailureParam::Null,
                        status_code: Some(500),
                        code: None,
                        body: None,
                        kind: FailureKind::Other,
                    });
                    break;
                }
            }
        }
    }
    .boxed()
}
