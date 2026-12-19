use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::ports::{RedisMarker, SpendCounterCache};
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_cache::backend::BackendError;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;

use super::fakes::{EventLog, ResetEvent};

// The counter and broadcast tiers B734's invalidation owns, failing only where a test asks.
pub struct FakeSpend {
    pub memory_fails: bool,
    pub redis_fails: bool,
    pub log: Arc<EventLog>,
}

impl FakeSpend {
    #[must_use]
    pub const fn new(log: Arc<EventLog>) -> Self {
        Self {
            memory_fails: false,
            redis_fails: false,
            log,
        }
    }
}

#[async_trait]
impl SpendCounterCache for FakeSpend {
    fn redis_handle(&self) -> Option<Arc<dyn RedisMarker>> {
        None
    }

    fn set_memory(&self, key: &str, value: f64, ttl: f64) -> Result<(), BackendError> {
        self.log.record(ResetEvent::Memory {
            key: key.to_owned(),
            value,
            ttl,
        });
        if self.memory_fails {
            return Err(BackendError::Unsupported("injected memory failure"));
        }
        Ok(())
    }

    async fn set_redis(
        &self,
        key: &str,
        value: f64,
        ttl: f64,
    ) -> Result<(), RedisCacheValuesError> {
        self.log.record(ResetEvent::Redis {
            key: key.to_owned(),
            value,
            ttl,
        });
        if self.redis_fails {
            Err(RedisCacheValuesError::TtlOutOfRange { seconds: ttl })
        } else {
            Ok(())
        }
    }

    async fn delete_redis(&self, _key: &str) -> Result<(), RedisAdminError> {
        Ok(())
    }
}

pub struct FakeTransport {
    pub log: Arc<EventLog>,
}

impl FakeTransport {
    #[must_use]
    pub const fn new(log: Arc<EventLog>) -> Self {
        Self { log }
    }
}

#[async_trait]
impl InvalidationTransport for FakeTransport {
    async fn publish(&self, cache_key: &str, new_value: Option<f64>, ttl: Option<f64>) {
        self.log.record(ResetEvent::Publish {
            key: cache_key.to_owned(),
            value: new_value,
            ttl,
        });
    }

    async fn evict_and_broadcast(&self, _cache_keys: &[String], _local: &dyn LocalEviction) {}
}
