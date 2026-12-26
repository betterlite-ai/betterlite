use async_trait::async_trait;
use betterlite_cache::cache_key::value::KeyObject;
use betterlite_cache::handler::call_types::should_store_result_in_cache;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_core::api::responses_stream_hooks::ports::{
    CacheWrite, DynamicCacheObject, PortFailure, ResponsesStreamCacheHandler,
    ResponsesStreamCacheTarget,
};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::app::inference::response_cache::attempt::CacheAttempt;

// the handler LiteLLM leaves on the logging object for a stream miss: the attempt's own kwargs, preset key and store check, over the cache the slot held
pub(crate) struct StreamWrite {
    pub(crate) attempt: Box<CacheAttempt>,
    pub(crate) kwargs: IndexMap<String, Json>,
}

// the hook hands its kwargs back as JSON, and the store reads them as the key's values
fn keyed(kwargs: &IndexMap<String, Json>) -> Result<KeyObject, PortFailure> {
    serde_json::to_value(kwargs)
        .and_then(serde_json::from_value::<KeyObject>)
        .map_err(|error| PortFailure {
            message: error.to_string(),
        })
}

impl ResponsesStreamCacheHandler for StreamWrite {
    fn request_kwargs(&self) -> Option<&IndexMap<String, Json>> {
        Some(&self.kwargs)
    }

    fn preset_cache_key(&self) -> Option<&str> {
        self.attempt.handler.preset_cache_key.as_deref()
    }

    fn original_function(&self) -> Option<&str> {
        Some(self.attempt.handler.original_function.name.as_str())
    }

    // the slot owns its Redis cache, so no dual cache stands over it
    fn dual_cache(&self) -> Option<DynamicCacheObject> {
        None
    }

    fn should_store_result_in_cache(
        &self,
        original_function: Option<&str>,
        kwargs: &IndexMap<String, Json>,
    ) -> Result<bool, PortFailure> {
        let supported = Some(self.attempt.cache.supported_call_types.as_slice());
        let name = original_function.unwrap_or_default();
        should_store_result_in_cache(name, supported, &keyed(kwargs)?).map_err(|error| {
            PortFailure {
                message: error.to_string(),
            }
        })
    }
}

#[async_trait]
impl ResponsesStreamCacheTarget for StreamWrite {
    // cache.add_cache(cached_response, **request_kwargs): the dumped response is stored as its JSON text under the kwargs' key
    fn add_cache(&self, write: CacheWrite) -> Result<(), PortFailure> {
        let stored = CacheableResult::Other(Json::Text(write.payload));
        let kwargs = keyed(&write.request_kwargs)?;
        self.attempt
            .write(&stored, &kwargs)
            .map_err(|error| PortFailure {
                message: error.to_string(),
            })
    }

    // the store already runs on the write tracker, so the awaited write only starts it
    async fn async_add_cache(&self, write: CacheWrite) -> Result<(), PortFailure> {
        self.add_cache(write)
    }
}
