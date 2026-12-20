use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, DeferredDelete, RedisMarker, SpendCounterCache,
};
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_cache::backend::BackendError;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::error::ScimKeyRowError;
use super::super::ports::{ScimKeyEviction, ScimKeyRows};

#[derive(Clone, Default)]
pub(crate) struct EventLog {
    entries: Arc<Mutex<Vec<String>>>,
}

impl EventLog {
    pub(crate) fn push(&self, entry: String) {
        lock(&self.entries).push(entry);
    }

    pub(crate) fn events(&self) -> Vec<String> {
        lock(&self.entries).clone()
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn key_row(json: &str) -> LiteLLMVerificationToken {
    serde_json::from_str(json).expect("the key row decodes")
}

pub(crate) struct WriteRecord {
    pub(crate) token: String,
    pub(crate) blocked: bool,
    pub(crate) metadata: Payload,
}

#[derive(Default)]
pub(crate) struct ScriptedRows {
    pub(crate) log: EventLog,
    pub(crate) candidates: Vec<LiteLLMVerificationToken>,
    pub(crate) fail_on: Vec<String>,
    pub(crate) read_fails: bool,
    pub(crate) writes: Mutex<Vec<WriteRecord>>,
}

#[async_trait]
impl ScimKeyRows for ScriptedRows {
    async fn candidate_keys(
        &self,
        _user_id: &str,
        blocked: bool,
    ) -> Result<Vec<LiteLLMVerificationToken>, ScimKeyRowError> {
        if self.read_fails {
            return Err(ScimKeyRowError::Decode(TokenDecodeError::NotAnObject));
        }
        self.log.push(format!("read:{blocked}"));
        Ok(self.candidates.clone())
    }

    async fn write_block(
        &self,
        token: &SecretString,
        blocked: bool,
        metadata: &Payload,
    ) -> Result<(), ScimKeyRowError> {
        let exposed = token.expose_secret().to_owned();
        self.log.push(format!("write:{exposed}"));
        if self.fail_on.contains(&exposed) {
            return Err(ScimKeyRowError::Decode(TokenDecodeError::NotAnObject));
        }
        lock(&self.writes).push(WriteRecord {
            token: exposed,
            blocked,
            metadata: metadata.clone(),
        });
        Ok(())
    }
}

pub(crate) struct RecordingEviction {
    pub(crate) log: EventLog,
}

#[async_trait]
impl ScimKeyEviction for RecordingEviction {
    async fn evict_key_object(&self, hashed_token: &SecretString) {
        self.log
            .push(format!("evict:{}", hashed_token.expose_secret()));
    }
}

// the auth cache the B734 eviction removes the key from, recording each sync delete it sees
#[derive(Clone, Default)]
pub(crate) struct RecordingCache {
    deleted: Arc<Mutex<Vec<String>>>,
}

impl RecordingCache {
    pub(crate) fn deleted(&self) -> Vec<String> {
        lock(&self.deleted).clone()
    }
}

#[async_trait]
impl AuthInvalidationCache for RecordingCache {
    fn redis_handle(&self, _key: &str) -> Option<Arc<dyn RedisMarker>> {
        None
    }

    fn management_ttl(&self) -> f64 {
        60.0
    }

    async fn write_management(
        &self,
        _key: &str,
        _payload: &Json,
        _ttl: Option<f64>,
    ) -> Result<(), InvalidationError> {
        Ok(())
    }

    fn delete_sync(&self, key: &str) -> Result<(), InvalidationError> {
        lock(&self.deleted).push(key.to_owned());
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

pub(crate) struct NoopSpend;

#[async_trait]
impl SpendCounterCache for NoopSpend {
    fn redis_handle(&self) -> Option<Arc<dyn RedisMarker>> {
        None
    }

    fn set_memory(&self, _key: &str, _value: f64, _ttl: f64) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_redis(
        &self,
        _key: &str,
        _value: f64,
        _ttl: f64,
    ) -> Result<(), RedisCacheValuesError> {
        Ok(())
    }

    async fn delete_redis(&self, _key: &str) -> Result<(), RedisAdminError> {
        Ok(())
    }
}

pub(crate) struct NoopTransport;

#[async_trait]
impl InvalidationTransport for NoopTransport {
    async fn publish(&self, _cache_key: &str, _new_value: Option<f64>, _ttl: Option<f64>) {}

    async fn evict_and_broadcast(&self, _cache_keys: &[String], _local: &dyn LocalEviction) {}
}
