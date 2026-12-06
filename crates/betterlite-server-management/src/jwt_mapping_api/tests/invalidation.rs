use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, DeferredDelete, RedisMarker, SpendCounterCache,
};
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_cache::backend::BackendError;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;

use crate::jwt_mapping_api::cache::JwtMappingCache;

#[derive(Default)]
struct RecordingAuth {
    writes: Mutex<Vec<String>>,
}

#[async_trait]
impl AuthInvalidationCache for RecordingAuth {
    fn redis_handle(&self, _key: &str) -> Option<Arc<dyn RedisMarker>> {
        None
    }

    fn management_ttl(&self) -> f64 {
        60.0
    }

    async fn write_management(
        &self,
        key: &str,
        _payload: &Json,
        _ttl: Option<f64>,
    ) -> Result<(), InvalidationError> {
        self.writes.lock().expect("writes").push(key.to_owned());
        Ok(())
    }

    fn delete_sync(&self, _key: &str) -> Result<(), InvalidationError> {
        Ok(())
    }

    async fn delete_async(&self, _key: &str) -> Result<(), InvalidationError> {
        Ok(())
    }

    async fn delete_pre_call(&self, _key: &str) -> Result<DeferredDelete, InvalidationError> {
        Ok(DeferredDelete::Unqueued)
    }

    fn delete_memory(&self, _key: &str) -> Result<(), BackendError> {
        Ok(())
    }

    fn delete_redis(&self, _key: &str) -> Result<(), RedisAdminError> {
        Ok(())
    }
}

#[derive(Default)]
struct RecordingSpend {
    sets: Mutex<Vec<String>>,
}

#[async_trait]
impl SpendCounterCache for RecordingSpend {
    fn redis_handle(&self) -> Option<Arc<dyn RedisMarker>> {
        None
    }

    fn set_memory(&self, _key: &str, _value: f64, _ttl: f64) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_redis(
        &self,
        key: &str,
        _value: f64,
        _ttl: f64,
    ) -> Result<(), RedisCacheValuesError> {
        self.sets.lock().expect("sets").push(key.to_owned());
        Ok(())
    }

    async fn delete_redis(&self, _key: &str) -> Result<(), RedisAdminError> {
        Ok(())
    }
}

#[derive(Default)]
struct RecordingTransport {
    calls: Mutex<Vec<Vec<String>>>,
}

impl RecordingTransport {
    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().expect("calls").clone()
    }
}

#[async_trait]
impl InvalidationTransport for RecordingTransport {
    async fn publish(&self, _cache_key: &str, _new_value: Option<f64>, _ttl: Option<f64>) {}

    async fn evict_and_broadcast(&self, cache_keys: &[String], _local: &dyn LocalEviction) {
        self.calls.lock().expect("calls").push(cache_keys.to_vec());
    }
}

#[tokio::test]
async fn auth_invalidation_evicts_through_the_transport() {
    let recorder = Arc::new(RecordingTransport::default());
    let transport: Arc<dyn InvalidationTransport> = recorder.clone();
    let invalidation = AuthInvalidation {
        auth: Arc::new(RecordingAuth::default()),
        usage: None,
        spend: Arc::new(RecordingSpend::default()),
        transport,
        clock: Arc::new(SystemClock),
        access_group_ttl: 60.0,
    };
    let keys = vec!["jwt_key_mapping:issuer-a:sub:user-1".to_owned()];
    JwtMappingCache::evict(&invalidation, &keys)
        .await
        .expect("the eviction");
    assert_eq!(recorder.calls(), vec![keys]);
}
