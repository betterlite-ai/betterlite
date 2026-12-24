use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_cache::backend::{
    BASE_DEFAULT_TTL_SECONDS, BackendError, CacheBackend, CacheResult, Ttl,
};
use betterlite_cache::configuration::cache::{Backend, Cache};
use betterlite_cache::coordinator::AsyncCacheProtocol as _;
use betterlite_cache::disk::DiskError;
use betterlite_cache::envelope::backend::StoredBackend;
use betterlite_cache::envelope::facade::{Clock, ResponseCache};
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_server_ops::cache_routes::admin::CacheAdminError;
use betterlite_server_ops::cache_routes::test_write::{ErrorLogger, SilentConsole, cache_facade};

pub(crate) type StepCache = ResponseCache<ErrorLogger, SilentConsole>;

// LiteLLM's add_cache writes with a plain SET, never SET NX
const REPLACE_EXISTING: bool = false;

// litellm.cache.cache, whichever backend the slot holds, behind the storage contract the envelope reads
struct SlotBackend {
    cache: Arc<Cache>,
}

// the envelope over the cache the slot holds right now, read through its own backend
pub(crate) fn slot_facade(cache: &Arc<Cache>) -> Result<StepCache, CacheAdminError> {
    let clock: Clock = Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64()
    });
    let backend = Arc::new(StoredBackend {
        backend: Arc::new(SlotBackend {
            cache: Arc::clone(cache),
        }),
    });
    cache_facade(cache, backend, clock)
}

fn adapter<Failure>(operation: &'static str, source: Failure) -> BackendError
where
    Failure: Error + Send + Sync + 'static,
{
    BackendError::Adapter {
        operation,
        source: Box::new(source),
    }
}

// the Redis reply decoder keeps JSON's shape; the envelope reads the same value as a CacheValue
fn stored_value(value: CachedValue) -> CacheValue {
    match value {
        CachedValue::Null => CacheValue::Null,
        CachedValue::Boolean(flag) => CacheValue::Boolean(flag),
        CachedValue::Number(number) => match number.as_i64() {
            Some(integer) => CacheValue::Integer(integer),
            None => number.as_f64().map_or(CacheValue::Null, CacheValue::Float),
        },
        CachedValue::Text(text) => CacheValue::Text(text),
        CachedValue::Array(items) => {
            CacheValue::Array(items.into_iter().map(stored_value).collect())
        }
        CachedValue::Object(fields) => {
            let mut converted = BTreeMap::new();
            for (name, field) in fields {
                converted.insert(name, stored_value(field));
            }
            CacheValue::Object(converted)
        }
    }
}

pub(super) fn redis_read<Failure: Error + Send + Sync + 'static>(
    result: Result<Option<CachedValue>, Failure>,
    operation: &'static str,
) -> CacheResult<Option<CacheValue>> {
    result
        .map(|found| found.map(stored_value))
        .map_err(|source| adapter(operation, source))
}

pub(super) fn disk_result<T>(result: Result<T, DiskError>, op: &'static str) -> CacheResult<T> {
    match result {
        Ok(value) => Ok(value),
        Err(source) => Err(adapter(op, source)),
    }
}

macro_rules! slot_backend {
    ($self:ident, get, $key:ident) => {{
        match &$self.cache.backend {
            Backend::Memory(memory) => memory.get_cache($key),
            Backend::Redis(redis) => redis_read(redis.values.get_cache($key), "get_cache"),
            Backend::Disk(disk) => disk_result(disk.get_cache($key), "get_cache"),
            Backend::Injected(injected) => injected.get_cache($key),
        }
    }};
    ($self:ident, set, $key:ident, $value:ident, $ttl:ident) => {{
        match &$self.cache.backend {
            Backend::Memory(memory) => memory.set_cache($key, $value, $ttl),
            Backend::Redis(redis) => {
                redis.values.set_cache($key, &$value, $ttl);
                Ok(())
            }
            Backend::Disk(disk) => disk_result(disk.set_cache($key, &$value, $ttl), "set_cache"),
            Backend::Injected(injected) => injected.set_cache($key, $value, $ttl),
        }
    }};
    ($self:ident, async_get, $key:ident) => {{
        match &$self.cache.backend {
            Backend::Memory(memory) => memory.async_get_cache($key).await,
            Backend::Redis(redis) => {
                redis_read(redis.async_get_cache($key).await, "async_get_cache")
            }
            Backend::Disk(disk) => disk_result(disk.async_get_cache($key).await, "async_get_cache"),
            Backend::Injected(injected) => injected.async_get_cache($key).await,
        }
    }};
    ($self:ident, batch, $key:ident, $value:ident, $ttl:ident) => {{
        match &$self.cache.backend {
            Backend::Redis(redis) => redis
                .values
                .batch_cache_write($key, &$value)
                .await
                .map_err(|source| adapter("batch_cache_write", source)),
            Backend::Injected(injected) => injected.batch_cache_write($key, $value, $ttl).await,
            Backend::Memory(_) | Backend::Disk(_) => {
                $self.async_set_cache($key, $value, $ttl).await
            }
        }
    }};
}

#[async_trait]
impl CacheBackend for SlotBackend {
    fn default_ttl(&self) -> i64 {
        match &self.cache.backend {
            Backend::Memory(memory) => memory.default_ttl(),
            Backend::Redis(redis) => redis.default_ttl,
            Backend::Injected(injected) => injected.default_ttl(),
            // DiskCache keeps BaseCache.default_ttl
            Backend::Disk(_) => BASE_DEFAULT_TTL_SECONDS,
        }
    }

    fn get_cache(&self, key: &str) -> CacheResult<Option<CacheValue>> {
        slot_backend!(self, get, key)
    }

    fn set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        slot_backend!(self, set, key, value, ttl)
    }

    async fn async_get_cache(&self, key: &str) -> CacheResult<Option<CacheValue>> {
        slot_backend!(self, async_get, key)
    }

    async fn async_set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        match &self.cache.backend {
            Backend::Memory(memory) => memory.async_set_cache(key, value, ttl).await,
            Backend::Redis(redis) => redis
                .values
                .async_set_cache(Some(key), &value, ttl, REPLACE_EXISTING)
                .await
                .map(|_stored| ())
                .map_err(|source| adapter("async_set_cache", source)),
            Backend::Disk(disk) => disk
                .async_set_cache(key, value, ttl)
                .await
                .map_err(|source| adapter("async_set_cache", source)),
            Backend::Injected(injected) => injected.async_set_cache(key, value, ttl).await,
        }
    }

    async fn async_set_cache_pipeline(
        &self,
        entries: Vec<(String, CacheValue)>,
        ttl: Ttl,
    ) -> CacheResult<()> {
        if let Backend::Injected(injected) = &self.cache.backend {
            return injected.async_set_cache_pipeline(entries, ttl).await;
        }
        // the embedding pipeline writes one entry per input, so each backend takes them one by one
        for (key, value) in entries {
            self.async_set_cache(&key, value, ttl).await?;
        }
        Ok(())
    }

    async fn batch_cache_write(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        slot_backend!(self, batch, key, value, ttl)
    }
}
