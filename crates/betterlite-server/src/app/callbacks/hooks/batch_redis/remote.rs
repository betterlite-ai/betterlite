use std::future::Future;
use std::sync::Arc;

use betterlite_cache::backend::CacheBackend as _;
use betterlite_cache::configuration::cache::{Backend, Cache};
use betterlite_cache::handler::value::to_json;
use betterlite_core::api::batch_precall::ports::{BatchCacheError, BatchPrecallRemote};
use betterlite_core::api::request_destination::RequestData;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache::RedisCache;

use crate::app::inference::response_cache::facade::SlotBackend;
use crate::health_shared::cached::json_from_cached;
use crate::proxy_logging::v3_limiter::batch::ports::cache::scan_keys;
use crate::shared_ports::cache::ResponseCacheSlot;

// litellm.cache as the hook reads it: whatever cache the slot holds when each call runs
pub(crate) struct ResponseCacheRemote {
    pub(crate) slot: Arc<ResponseCacheSlot>,
}

// isinstance(litellm.cache.cache, RedisCache): only a Redis response cache is scanned and batch-read
fn redis_backend(cache: &Cache) -> Option<&RedisCache> {
    match &cache.backend {
        Backend::Redis(redis) => Some(redis),
        Backend::Memory(_) | Backend::Disk(_) | Backend::Injected(_) => None,
    }
}

impl BatchPrecallRemote for ResponseCacheRemote {
    fn is_redis(&self) -> bool {
        self.slot
            .get()
            .is_some_and(|cache| redis_backend(&cache).is_some())
    }

    // the replaced read always gets the request's preset key, so nothing derives one here
    fn cache_key(&self, _data: &RequestData) -> Option<String> {
        None
    }

    fn scan(
        &self,
        pattern: &str,
        count: usize,
    ) -> impl Future<Output = Result<Vec<String>, BatchCacheError>> + Send {
        let held = self.slot.get();
        async move {
            let Some(cache) = held else {
                return Ok(Vec::new());
            };
            let Some(redis) = redis_backend(&cache) else {
                return Ok(Vec::new());
            };
            scan_keys(redis, pattern, count).await
        }
    }

    // async_batch_get_cache on the response cache's RedisCache, keeping only the keys that hold a value
    fn batch_get(
        &self,
        keys: &[String],
    ) -> impl Future<Output = Result<Vec<(String, Json)>, BatchCacheError>> + Send {
        let held = self.slot.get();
        async move {
            let Some(cache) = held else {
                return Ok(Vec::new());
            };
            let Some(redis) = redis_backend(&cache) else {
                return Ok(Vec::new());
            };
            let listed: Vec<Option<&str>> = keys.iter().map(|key| Some(key.as_str())).collect();
            let values = redis
                .async_batch_get_cache(&listed)
                .await
                .map_err(|error| BatchCacheError::Failed {
                    message: error.to_string(),
                })?;
            Ok(values
                .into_iter()
                .filter_map(|(key, value)| value.map(|found| (key, json_from_cached(found))))
                .collect())
        }
    }

    // litellm.cache.cache.async_get_cache, which reads a memory or disk response cache as well as a Redis one
    fn get(&self, key: &str) -> impl Future<Output = Result<Option<Json>, BatchCacheError>> + Send {
        let held = self.slot.get();
        async move {
            let Some(cache) = held else {
                return Ok(None);
            };
            let backend = SlotBackend { cache };
            let found =
                backend
                    .async_get_cache(key)
                    .await
                    .map_err(|error| BatchCacheError::Failed {
                        message: error.to_string(),
                    })?;
            Ok(found.as_ref().and_then(to_json))
        }
    }
}
