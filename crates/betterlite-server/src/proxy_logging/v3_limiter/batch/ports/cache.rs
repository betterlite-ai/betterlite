use crate::proxy_logging::v3_limiter::caches::UsageCachePorts;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_cache::batch_reads::{BatchReadOptions, BatchReads as _};
use betterlite_cache::dual_cache::CacheOptions;
use betterlite_core::api::batch_enqueued_reserve::store::{
    BatchEnqueuedReserveError, EnqueuedTokenCounters,
};
use betterlite_core::api::batch_limit_counters::ports::BatchWindowCache;
use betterlite_core::api::batch_limit_counters::records::WindowStartValue;
use betterlite_core::api::batch_precall::ports::{
    BatchCacheError, BatchPrecallMemory, BatchPrecallRemote,
};
use betterlite_core::api::request_destination::RequestData;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache::RedisCache;
use serde_json::Number;
use std::convert::Infallible;
use std::future::Future;
use std::sync::{Arc, PoisonError};
use std::time::Duration;
pub(crate) const fn local_options(ttl: Option<f64>) -> CacheOptions {
    CacheOptions {
        ttl,
        local_only: true,
        refresh_ttl: false,
    }
}
impl BatchPrecallMemory for UsageCachePorts {
    fn keys(&self) -> Vec<String> {
        let Ok(entries) = self.cache.in_memory_cache.ttl_entries() else {
            return Vec::new();
        };
        entries.into_iter().map(|(key, _)| key).collect()
    }
    fn get(&self, key: &str) -> Result<Option<Json>, BatchCacheError> {
        Ok(self.cache.get_cache(key, true))
    }
    fn set(
        &self,
        key: &str,
        value: Json,
        ttl_seconds: f64,
    ) -> impl Future<Output = Result<(), BatchCacheError>> + Send {
        let cache = Arc::clone(&self.cache);
        async move {
            let options = local_options(Some(ttl_seconds));
            cache.async_set_cache(key, &value, options).await;
            Ok(())
        }
    }
    fn set_many(
        &self,
        entries: Vec<(String, Json)>,
        ttl_seconds: f64,
    ) -> impl Future<Output = Result<(), BatchCacheError>> + Send {
        let cache = Arc::clone(&self.cache);
        let options = local_options(Some(ttl_seconds));
        async move {
            for (key, value) in &entries {
                cache.async_set_cache(key, value, options).await;
            }
            Ok(())
        }
    }
}
impl BatchPrecallRemote for UsageCachePorts {
    fn is_redis(&self) -> bool {
        let read = self.cache.redis_cache.read();
        read.unwrap_or_else(PoisonError::into_inner).is_some()
    }
    fn cache_key(&self, _data: &RequestData) -> Option<String> {
        None
    }
    fn scan(
        &self,
        pattern: &str,
        count: usize,
    ) -> impl Future<Output = Result<Vec<String>, BatchCacheError>> + Send {
        let redis = {
            let guard = self
                .cache
                .redis_cache
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            let cloned = guard.clone();
            drop(guard);
            cloned
        };
        async move {
            let Some(remote) = redis else {
                return Ok(Vec::new());
            };
            scan_keys(&remote, pattern, count).await
        }
    }
    fn batch_get(
        &self,
        keys: &[String],
    ) -> impl Future<Output = Result<Vec<(String, Json)>, BatchCacheError>> + Send {
        let cache = Arc::clone(&self.cache);
        let owned_keys = keys.to_vec();
        async move {
            let options = BatchReadOptions {
                local_only: false,
                throttle_redis: true,
            };
            let Some(values) = cache.async_batch_get_cache(&owned_keys, options).await else {
                return Ok(Vec::new());
            };
            Ok(owned_keys
                .into_iter()
                .zip(values)
                .filter_map(|(key, value)| value.map(|item| (key, item)))
                .collect())
        }
    }
    fn get(&self, key: &str) -> impl Future<Output = Result<Option<Json>, BatchCacheError>> + Send {
        let cache = Arc::clone(&self.cache);
        async move { Ok(cache.async_get_cache(key, false).await) }
    }
}
// RedisCache.async_scan_iter as text keys, for the limiter's own Redis and the response cache's
pub(crate) async fn scan_keys(
    redis: &RedisCache,
    pattern: &str,
    count: usize,
) -> Result<Vec<String>, BatchCacheError> {
    let scanned = redis.counters.async_scan_iter(pattern, count).await;
    let keys = scanned.map_err(|error| BatchCacheError::Failed {
        message: error.to_string(),
    })?;
    keys.into_iter()
        .map(|bytes| {
            String::from_utf8(bytes).map_err(|error| BatchCacheError::Failed {
                message: error.to_string(),
            })
        })
        .collect()
}
impl BatchWindowCache for UsageCachePorts {
    type Error = Infallible;
    fn get(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<Option<WindowStartValue>, Infallible>> + Send {
        let cache = Arc::clone(&self.cache);
        async move {
            let value = cache.async_get_cache(key, false).await;
            Ok(value.and_then(|item| window_start_from_json(&item)))
        }
    }
}
pub(crate) fn window_start_from_json(value: &Json) -> Option<WindowStartValue> {
    match value {
        Json::Number(number) => number
            .as_i64()
            .map(WindowStartValue::Integer)
            .or_else(|| number.as_f64().map(WindowStartValue::Float)),
        Json::Text(text) => Some(WindowStartValue::Text(text.clone())),
        Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
    }
}
impl EnqueuedTokenCounters for UsageCachePorts {
    fn get(&mut self, counter_key: &str) -> Result<Option<i64>, BatchEnqueuedReserveError> {
        match self.cache.get_cache(counter_key, true) {
            None | Some(Json::Null) => Ok(None),
            Some(Json::Number(number)) => number
                .as_i64()
                .map(Some)
                .ok_or(BatchEnqueuedReserveError::StoredCounter),
            Some(Json::Text(text)) => text
                .parse::<i64>()
                .map(Some)
                .map_err(|_parse| BatchEnqueuedReserveError::StoredCounter),
            Some(Json::Bool(_) | Json::List(_) | Json::Object(_)) => {
                Err(BatchEnqueuedReserveError::StoredCounter)
            }
        }
    }
    fn set(
        &mut self,
        counter_key: &str,
        value: i64,
        ttl_seconds: i64,
    ) -> Result<(), BatchEnqueuedReserveError> {
        let seconds = u64::try_from(ttl_seconds)
            .map_err(|source| BatchEnqueuedReserveError::TtlOutOfRange { source })?;
        let ttl = Duration::from_secs(seconds).as_secs_f64();
        let number = Json::Number(Number::from(value));
        self.cache
            .set_cache(counter_key, &number, local_options(Some(ttl)));
        Ok(())
    }
}
