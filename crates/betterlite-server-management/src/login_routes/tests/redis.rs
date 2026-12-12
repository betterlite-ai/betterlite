use betterlite_redis::redis_cache::{
    RedisCache,
    connect::{RedisCacheOptions, connect},
};
use betterlite_redis::redis_client_reuse::{
    breaker::{BreakerAdmission, BreakerOpen},
    breaker_gate::BreakerGate,
    service_event::ServiceEvent,
    service_hooks::ServiceHooks,
    store::RedisClientStore,
    transport::RedisCacheFamily,
};
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_redis_fixture::server::RedisFixture;
use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;

struct Hooks;
impl ServiceHooks for Hooks {
    fn success(&self, _event: &ServiceEvent) {}
    fn failure(&self, _event: &ServiceEvent, _error: &(dyn Error + Send + Sync)) {}
}
struct Gate;
impl BreakerGate for Gate {
    fn enter(&self, _name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        Ok(BreakerAdmission::from(1))
    }
    fn exit(&self, _admission: BreakerAdmission) {}
    fn record_failure(&self, _error: &(dyn Error + Send + Sync)) {}
    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn Error + Send + Sync)) {}
}

pub(super) async fn cache(fixture: &RedisFixture) -> RedisCache {
    let encoded = serde_json::to_string(&BTreeMap::from([("url", fixture.as_ref())])).unwrap();
    let overrides: RedisOverrides = serde_json::from_str(&encoded).unwrap();
    connect(
        RedisCacheOptions {
            overrides,
            family: RedisCacheFamily::Standalone,
            namespace: None,
            default_ttl: 60,
            redis_flush_size: None,
            default_major_version: 7,
            factory: Arc::new(LiveClientFactory::new(None)),
            store: Arc::new(RedisClientStore::new()),
            hooks: Arc::new(Hooks),
            gate: Arc::new(Gate),
        },
        &BTreeMap::<String, String>::new(),
    )
    .await
    .unwrap()
}
