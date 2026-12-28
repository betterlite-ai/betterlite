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
use betterlite_cache::disk::DiskCache;
use betterlite_cache::envelope::backend::StoredBackend;
use betterlite_cache::envelope::facade::{Clock, ResponseCache};
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_redact::secret::Redactor;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_server_ops::cache_routes::admin::CacheAdminError;
use betterlite_server_ops::cache_routes::test_write::{ErrorLogger, SilentConsole, cache_facade};

pub(crate) type StepCache = ResponseCache<ErrorLogger, SilentConsole>;

// LiteLLM's add_cache writes with a plain SET, never SET NX
const REPLACE_EXISTING: bool = false;

// litellm.cache.cache, whichever backend the slot holds, behind the storage contract the envelope reads
pub(crate) struct SlotBackend {
    pub(crate) cache: Arc<Cache>,
}

// the Redis cache answers its decoder's values and its own errors, so the contract reads it through this
struct RedisSlot<'slot> {
    redis: &'slot RedisCache,
}

// the disk cache answers its own errors, so the contract reads it through this
struct DiskSlot<'slot> {
    disk: &'slot DiskCache,
}

// the slot's backend for one call; memory and injected stores already speak the contract
enum Store<'slot> {
    Contract(&'slot dyn CacheBackend),
    Redis(RedisSlot<'slot>),
    Disk(DiskSlot<'slot>),
}

// the envelope over the cache the slot holds right now, read through its own backend
pub(crate) fn slot_facade(
    cache: &Arc<Cache>,
    redactor: Arc<Redactor>,
) -> Result<StepCache, CacheAdminError> {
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
    cache_facade(cache, backend, clock, redactor)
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
        CachedValue::Number(number) => number.as_i64().map_or_else(
            || number.as_f64().map_or(CacheValue::Null, CacheValue::Float),
            CacheValue::Integer,
        ),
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

fn redis_read<Failure>(
    operation: &'static str,
    found: Result<Option<CachedValue>, Failure>,
) -> CacheResult<Option<CacheValue>>
where
    Failure: Error + Send + Sync + 'static,
{
    found
        .map(|value| value.map(stored_value))
        .map_err(|source| adapter(operation, source))
}

impl SlotBackend {
    fn store(&self) -> Store<'_> {
        match &self.cache.backend {
            Backend::Memory(memory) => Store::Contract(&**memory),
            Backend::Injected(injected) => Store::Contract(injected.as_ref()),
            Backend::Redis(redis) => Store::Redis(RedisSlot { redis }),
            Backend::Disk(disk) => Store::Disk(DiskSlot { disk }),
        }
    }
}

impl Store<'_> {
    fn contract(&self) -> &dyn CacheBackend {
        match self {
            Store::Contract(store) => *store,
            Store::Redis(redis) => redis,
            Store::Disk(disk) => disk,
        }
    }
}

#[async_trait]
impl CacheBackend for SlotBackend {
    fn default_ttl(&self) -> i64 {
        self.store().contract().default_ttl()
    }

    fn get_cache(&self, key: &str) -> CacheResult<Option<CacheValue>> {
        self.store().contract().get_cache(key)
    }

    fn set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        self.store().contract().set_cache(key, value, ttl)
    }

    async fn async_get_cache(&self, key: &str) -> CacheResult<Option<CacheValue>> {
        self.store().contract().async_get_cache(key).await
    }

    async fn async_set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        self.store()
            .contract()
            .async_set_cache(key, value, ttl)
            .await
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
        // MemoryCache leaves batch_cache_write unsupported, so a batched write to memory is its plain write
        if let Backend::Memory(memory) = &self.cache.backend {
            return memory.async_set_cache(key, value, ttl).await;
        }
        self.store()
            .contract()
            .batch_cache_write(key, value, ttl)
            .await
    }
}

#[async_trait]
impl CacheBackend for RedisSlot<'_> {
    fn default_ttl(&self) -> i64 {
        self.redis.default_ttl
    }

    fn get_cache(&self, key: &str) -> CacheResult<Option<CacheValue>> {
        redis_read("get_cache", self.redis.values.get_cache(key))
    }

    fn set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        self.redis.values.set_cache(key, &value, ttl);
        Ok(())
    }

    async fn async_get_cache(&self, key: &str) -> CacheResult<Option<CacheValue>> {
        redis_read("async_get_cache", self.redis.async_get_cache(key).await)
    }

    async fn async_set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        self.redis
            .values
            .async_set_cache(Some(key), &value, ttl, REPLACE_EXISTING)
            .await
            .map(|_stored| ())
            .map_err(|source| adapter("async_set_cache", source))
    }

    async fn batch_cache_write(&self, key: &str, value: CacheValue, _ttl: Ttl) -> CacheResult<()> {
        self.redis
            .values
            .batch_cache_write(key, &value)
            .await
            .map_err(|source| adapter("batch_cache_write", source))
    }
}

#[async_trait]
impl CacheBackend for DiskSlot<'_> {
    // DiskCache keeps BaseCache.default_ttl
    fn default_ttl(&self) -> i64 {
        BASE_DEFAULT_TTL_SECONDS
    }

    fn get_cache(&self, key: &str) -> CacheResult<Option<CacheValue>> {
        self.disk
            .get_cache(key)
            .map_err(|source| adapter("get_cache", source))
    }

    fn set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        self.disk
            .set_cache(key, &value, ttl)
            .map_err(|source| adapter("set_cache", source))
    }

    async fn async_get_cache(&self, key: &str) -> CacheResult<Option<CacheValue>> {
        self.disk
            .async_get_cache(key)
            .await
            .map_err(|source| adapter("async_get_cache", source))
    }

    async fn async_set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        self.disk
            .async_set_cache(key, value, ttl)
            .await
            .map_err(|source| adapter("async_set_cache", source))
    }

    async fn batch_cache_write(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        self.async_set_cache(key, value, ttl).await
    }
}
