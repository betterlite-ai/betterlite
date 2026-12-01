#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::connect::{RedisCacheOptions, connect};
use betterlite_redis::redis_client_reuse::breaker::{BreakerAdmission, BreakerOpen};
use betterlite_redis::redis_client_reuse::breaker_gate::BreakerGate;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_redis::redis_live_client::LiveClientFactory;
use rust_decimal::Decimal;

use super::support::{PLAIN, key};
use crate::central_auth_checks::input::CounterBatch as _;
use crate::spend_counter_batch::scope::SpendCounterScope;

// port 1 is closed, so the batch's reads fail at the connect step and the cache records the attempt
const DEAD_REDIS: &str = r#"{"host":"127.0.0.1","port":1}"#;

struct NoHooks;

impl ServiceHooks for NoHooks {
    fn success(&self, _event: &ServiceEvent) {}

    fn failure(&self, _event: &ServiceEvent, _error: &(dyn Error + Send + Sync)) {}
}

#[derive(Default)]
struct RecordingGate {
    calls: Mutex<Vec<&'static str>>,
}

impl RecordingGate {
    fn calls(&self) -> Vec<&'static str> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl BreakerGate for RecordingGate {
    fn enter(&self, name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name);
        Ok(BreakerAdmission::from(0))
    }

    fn exit(&self, _admission: BreakerAdmission) {}

    fn record_failure(&self, _error: &(dyn Error + Send + Sync)) {}

    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn Error + Send + Sync)) {}
}

async fn dead_redis(gate: Arc<dyn BreakerGate>) -> RedisCache {
    let overrides: RedisOverrides =
        serde_json::from_str(DEAD_REDIS).expect("the override fixture builds");
    let options = RedisCacheOptions {
        overrides,
        family: RedisCacheFamily::Standalone,
        namespace: None,
        default_ttl: 60,
        redis_flush_size: None,
        default_major_version: 7,
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(NoHooks),
        gate,
    };
    connect(options, &BTreeMap::<String, String>::new())
        .await
        .expect("the dead client builds")
}

// the trait impl is what the stage wires, so a read for a bound admission key reaches the batch, and a released batch takes no more recorded values
#[tokio::test]
async fn counter_batch_trait_forwards_to_the_request_batch() {
    let gate = Arc::new(RecordingGate::default());
    let recording: Arc<dyn BreakerGate> = Arc::clone(&gate);
    let cache = Arc::new(dead_redis(recording).await);
    let scope = SpendCounterScope::default();
    let _guard = scope.enter(Some(&cache), &BTreeSet::new());
    let token = key(PLAIN);

    scope.bind(&token, None);
    let bound = scope
        .read_spend_counter("spend:team:team-1")
        .await
        .expect("the batched read");
    assert!(bound.is_none(), "the dead cache has no value to return");
    assert_eq!(
        gate.calls(),
        vec!["async_batch_get_cache"],
        "binding the admission keys sent their read through the request batch"
    );

    scope.release();
    scope.record_spend_counter_value("spend:team:team-1", Decimal::new(5, 0));
    let closed = scope
        .read_spend_counter("spend:team:team-1")
        .await
        .expect("the closed read");
    assert!(
        closed.is_none(),
        "a released batch takes no more recorded values"
    );
}
