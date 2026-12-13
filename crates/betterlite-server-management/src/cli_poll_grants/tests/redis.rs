#![cfg(test)]

use super::{ID, PATH, TWO, flow, get, harness, routes};
use crate::cli_login_flow::cache::{Shared, Stores};
use crate::sso_login_entry::state::SharedEntropy;
use betterlite_redis::redis_cache::connect::{RedisCacheOptions, connect};
use betterlite_redis::redis_client_reuse::{
    breaker::{BreakerAdmission, BreakerOpen},
    breaker_gate::BreakerGate,
    service_event::ServiceEvent,
    service_hooks::ServiceHooks,
    store::RedisClientStore,
    transport::RedisCacheFamily,
};
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_redis_fixture::server::RedisFixture;
use chrono::DateTime;
use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;

struct Backend;

impl BreakerGate for Backend {
    fn enter(&self, _: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        Ok(BreakerAdmission::from(1_u64))
    }
    fn exit(&self, _: BreakerAdmission) {}
    fn record_failure(&self, _: &(dyn Error + Send + Sync)) {}
    fn swallowed(&self, _: &BreakerAdmission, _: &(dyn Error + Send + Sync)) {}
}

impl ServiceHooks for Backend {
    fn success(&self, _: &ServiceEvent) {}
    fn failure(&self, _: &ServiceEvent, _: &(dyn Error + Send + Sync)) {}
}

async fn shared(server: &RedisFixture) -> Shared {
    let settings = BTreeMap::from([("url", server.as_ref())]);
    let options = RedisCacheOptions {
        overrides: serde_json::from_value(serde_json::to_value(settings).unwrap()).unwrap(),
        family: RedisCacheFamily::Standalone,
        namespace: Some("cli-poll".to_owned()),
        default_ttl: 60,
        redis_flush_size: None,
        default_major_version: 7,
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(Backend),
        gate: Arc::new(Backend),
    };
    let redis = connect(options, &BTreeMap::<String, String>::new())
        .await
        .unwrap();
    Shared(Arc::new(redis))
}

#[tokio::test]
async fn consumes_both_cache_entries() {
    let server = RedisFixture::start().await.unwrap();
    let app = harness();
    app.stores.save(ID, &flow(TWO)).await.unwrap();
    let stores = Stores {
        local: app.stores.local.clone(),
        redis: Some(Arc::new(shared(&server).await)),
    };
    stores.save(ID, &flow(TWO)).await.unwrap();
    let router = routes(
        stores,
        &app.config,
        SharedEntropy::default(),
        Arc::new(|| DateTime::UNIX_EPOCH),
    );
    get(&router, &format!("{PATH}?team_id=a"), Some("poll"), 200).await;
    get(&router, PATH, Some("poll"), 400).await;
    get(&app.router, PATH, Some("poll"), 400).await;
}
