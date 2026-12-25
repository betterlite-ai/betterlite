use std::future::ready;
use std::sync::{Arc, Mutex};

use crate::key_events::types::{KeyEventCaller, UpdatedEvent};
use crate::key_patch_fields::Row;
use crate::key_update_write::effects::{UpdateEvents, UpdatedDelivery};
use async_trait::async_trait;
use betterlite_auth::auth_invalidation::ports::{RedisMarker, SpendCounterCache};
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_auth::auth_pubsub::message::Invalidation;
use betterlite_cache::backend::BackendError;
use betterlite_db::key_user_writes::retry::{FailureEvent, FailureFuture, FailureSink};
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;

#[derive(Default)]
pub(crate) struct Recording {
    pub(crate) calls: Mutex<Vec<String>>,
    pub(crate) events: Mutex<Vec<(UpdatedEvent, KeyEventCaller, Option<String>)>>,
    pub(crate) team_moves: Mutex<Vec<TeamMove>>,
    pub(crate) retries: Mutex<Vec<String>>,
    pub(crate) spend_writes: Mutex<Vec<String>>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct TeamMove {
    pub(crate) key: Row,
    pub(crate) destination: String,
    pub(crate) caller: Option<String>,
    pub(crate) allowed: bool,
}

impl FailureSink for Recording {
    fn record(&self, event: FailureEvent<'_>) -> FailureFuture<'_> {
        self.retries.lock().unwrap().push(event.error.to_string());
        Box::pin(ready(()))
    }
}
impl JitterSource for Recording {
    fn uniform_nanos(&self, _upper_exclusive_nanos: u64) -> u64 {
        0_u64
    }
}
#[async_trait]
impl SpendCounterCache for Recording {
    fn redis_handle(&self) -> Option<Arc<dyn RedisMarker>> {
        None
    }
    fn set_memory(&self, key: &str, _value: f64, _ttl: f64) -> Result<(), BackendError> {
        self.spend_writes
            .lock()
            .map_err(|_poison| BackendError::Unsupported("spend recording lock"))?
            .push(key.to_owned());
        Err(BackendError::Unsupported("bulk spend refresh"))
    }
    async fn set_redis(
        &self,
        _key: &str,
        _value: f64,
        _ttl: f64,
    ) -> Result<(), RedisCacheValuesError> {
        panic!("bulk updates must not refresh spend")
    }
    async fn delete_redis(&self, _key: &str) -> Result<(), RedisAdminError> {
        panic!("bulk updates must not refresh spend")
    }
}
#[async_trait]
impl InvalidationTransport for Recording {
    async fn publish(&self, cache_key: &str, new_value: Option<f64>, ttl: Option<f64>) {
        assert_eq!((new_value, ttl), (None, None));
        self.calls
            .lock()
            .unwrap()
            .push(format!("publish:{cache_key}"));
    }
    async fn evict_and_broadcast(&self, cache_keys: &[String], local: &dyn LocalEviction) {
        for key in cache_keys {
            local
                .apply(Invalidation {
                    cache_key: key.clone(),
                    new_value: None,
                    ttl: None,
                })
                .unwrap();
            self.calls.lock().unwrap().push(format!("broadcast:{key}"));
        }
    }
}
impl UpdateEvents for Recording {
    fn schedule(&self, event: UpdatedEvent, caller: KeyEventCaller, changed_by: Option<&str>) {
        self.calls
            .lock()
            .unwrap()
            .push(String::from("hook:scheduled"));
        self.events
            .lock()
            .unwrap()
            .push((event, caller, changed_by.map(str::to_owned)));
    }
}

#[async_trait]
impl UpdatedDelivery for Recording {
    async fn deliver(
        self: Arc<Self>,
        event: UpdatedEvent,
        caller: KeyEventCaller,
        changed_by: Option<String>,
    ) {
        self.schedule(event, caller, changed_by.as_deref());
    }
}
