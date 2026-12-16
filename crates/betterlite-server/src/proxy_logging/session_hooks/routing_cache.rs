use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_models::decisions::Json;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;
use betterlite_router::sensitive_data_routing::ports::SensitiveRoutingCache;

#[derive(Debug, thiserror::Error)]
pub(super) enum RoutingCacheError {
    #[error(transparent)]
    Redis(#[from] RedisCacheError),
    #[error(transparent)]
    Set(#[from] RedisCacheValuesError),
}

pub(super) struct UsageSensitiveRoutingCache {
    pub(super) cache: Arc<DualCache<LocalMemoryOps>>,
}

#[async_trait]
impl SensitiveRoutingCache for UsageSensitiveRoutingCache {
    type Error = RoutingCacheError;

    fn redis_configured(&self) -> bool {
        super::redis_tier(&self.cache).is_some()
    }

    async fn redis_get(&self, key: &str) -> Result<Option<String>, Self::Error> {
        let stored = self.redis_stored(key).await?;
        Ok(text_routing(stored))
    }

    async fn redis_ttl(&self, key: &str) -> Result<Option<Duration>, Self::Error> {
        match super::redis_tier(&self.cache) {
            Some(redis) => {
                let storage = storage_key(key);
                let seconds = redis.async_get_ttl(storage.as_ref()).await?;
                Ok(seconds
                    .and_then(|remaining| u64::try_from(remaining).ok())
                    .map(Duration::from_secs))
            }
            None => Ok(None),
        }
    }

    async fn redis_set(&self, key: &str, value: &str, ttl: Duration) -> Result<(), Self::Error> {
        let Some(redis) = super::redis_tier(&self.cache) else {
            return Ok(());
        };
        let storage = storage_key(key);
        let _stored = redis
            .values
            .async_set_cache(
                Some(storage.as_ref()),
                value,
                Some(ttl.as_secs_f64()),
                false,
            )
            .await?;
        Ok(())
    }

    async fn memory_get(&self, key: &str) -> Option<String> {
        let storage = storage_key(key);
        let local_key = super::local_cache_key(storage.as_ref());
        match self.cache.async_get_cache(local_key.as_ref(), true).await {
            Some(Json::Text(text)) => Some(text),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => None,
        }
    }

    async fn memory_set(&self, key: &str, value: &str, ttl: Duration) {
        let stored = Json::Text(super::json_quoted(value));
        let options = CacheOptions {
            ttl: Some(ttl.as_secs_f64()),
            local_only: true,
            refresh_ttl: false,
        };
        let storage = storage_key(key);
        let local_key = super::local_cache_key(storage.as_ref());
        self.cache
            .async_set_cache(local_key.as_ref(), &stored, options)
            .await;
    }
}

impl UsageSensitiveRoutingCache {
    async fn redis_stored(&self, key: &str) -> Result<Option<CachedValue>, RoutingCacheError> {
        let Some(redis) = super::redis_tier(&self.cache) else {
            return Ok(None);
        };
        let storage = storage_key(key);
        redis
            .async_get_cache(storage.as_ref())
            .await
            .map_err(RoutingCacheError::from)
    }
}

fn text_routing(stored: Option<CachedValue>) -> Option<String> {
    match stored {
        Some(CachedValue::Text(text)) => Some(text),
        Some(
            CachedValue::Null
            | CachedValue::Boolean(_)
            | CachedValue::Number(_)
            | CachedValue::Array(_)
            | CachedValue::Object(_),
        )
        | None => None,
    }
}

// Only transformed principals use the reserved tenant marker, so session IDs cannot select a namespace.
fn storage_key(key: &str) -> Cow<'_, str> {
    match key.strip_prefix("{sensitive_route:~") {
        Some(suffix) => Cow::Owned(format!("{{sensitive_route_v2:{suffix}")),
        None => Cow::Borrowed(key),
    }
}
