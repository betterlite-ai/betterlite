#![cfg(test)]

use super::{COMPLETE, FORM, Fake, ID, login, post, ready, text};
use crate::cli_login_flow::cache::{Shared, Store as _};
use crate::cli_login_flow::error::LoginError;
use axum::http::StatusCode;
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
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_redis_fixture::server::RedisFixture;
use redis::Client;
use redis::cmd;
use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
struct Circuit(AtomicBool);

impl BreakerGate for Circuit {
    fn enter(&self, name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        if self.0.load(Ordering::Relaxed) {
            return Err(BreakerOpen { name });
        }
        Ok(BreakerAdmission::from(1_u64))
    }
    fn exit(&self, _admission: BreakerAdmission) {}
    fn record_failure(&self, _error: &(dyn Error + Send + Sync)) {}
    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn Error + Send + Sync)) {}
}

impl ServiceHooks for Circuit {
    fn success(&self, _event: &ServiceEvent) {}
    fn failure(&self, _event: &ServiceEvent, _error: &(dyn Error + Send + Sync)) {}
}

async fn connect_cache(server: &RedisFixture, circuit: &Arc<Circuit>) -> Arc<RedisCache> {
    let settings = BTreeMap::from([("url", server.as_ref())]);
    let options = RedisCacheOptions {
        overrides: serde_json::from_slice(&serde_json::to_vec(&settings).unwrap()).unwrap(),
        family: RedisCacheFamily::Standalone,
        namespace: Some("cli-tests".to_owned()),
        default_ttl: 3,
        redis_flush_size: None,
        default_major_version: 7,
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::<Circuit>::clone(circuit),
        gate: Arc::<Circuit>::clone(circuit),
    };
    Arc::new(
        connect(options, &BTreeMap::<String, String>::new())
            .await
            .unwrap(),
    )
}

#[tokio::test]
async fn redis_owns_the_session() {
    let server = RedisFixture::start().await.unwrap();
    let circuit = Arc::new(Circuit::default());
    let redis = connect_cache(&server, &circuit).await;
    let shared = Arc::new(Shared(Arc::<RedisCache>::clone(&redis)));
    let local = Arc::new(Fake::default());
    let mut state = login(&local);
    state.stores.save(ID, &ready()).await.unwrap();
    state.stores.redis = Some(Arc::<Shared>::clone(&shared));
    assert!(matches!(
        state.stores.load(ID).await,
        Err(LoginError::Expired)
    ));
    let key = format!("cli_sso_session:flow:{ID}");
    let stored = redis
        .values
        .async_set_cache(Some(&key), &ready(), Some(10.0_f64), false)
        .await
        .unwrap();
    assert_eq!(stored, Some(true));
    assert_eq!(post(&state, COMPLETE, FORM).await.status(), StatusCode::OK);
    let flow = state.stores.load(ID).await.unwrap();
    assert!(flow.user_code_verified);
    assert_eq!(flow.poll_secret_hash, "poll");
    let ttl = redis.async_get_ttl(&key).await.unwrap().unwrap();
    assert!((590..=600).contains(&ttl));
    assert_eq!(shared.increment("starts", 60).await.unwrap(), 1);
    assert_eq!(shared.increment("starts", 60).await.unwrap(), 2);
    circuit.0.store(true, Ordering::Relaxed);
    assert!(matches!(
        state.stores.load(ID).await,
        Err(LoginError::Expired)
    ));
    assert!(state.stores.save(ID, &flow).await.is_err());
    assert_eq!(local.writes.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn failed_redis_write_is_a_server_error() {
    let server = RedisFixture::start().await.unwrap();
    let circuit = Arc::new(Circuit::default());
    let redis = connect_cache(&server, &circuit).await;
    let shared = Arc::new(Shared(Arc::<RedisCache>::clone(&redis)));
    let mut state = login(&Arc::new(Fake::default()));
    state.stores.redis = Some(Arc::<Shared>::clone(&shared));
    let key = format!("cli_sso_session:flow:{ID}");
    assert_eq!(
        redis
            .values
            .async_set_cache(Some(&key), &ready(), Some(600.0_f64), false)
            .await
            .unwrap(),
        Some(true)
    );
    assert!(!state.stores.load(ID).await.unwrap().user_code_verified);
    // past maxmemory SET fails with OOM while GET works, and the cache swallows the failed SET as None
    let client = Client::open(server.as_ref()).unwrap();
    let mut connection = client.get_multiplexed_async_connection().await.unwrap();
    let policy: String = cmd("CONFIG")
        .arg("SET")
        .arg("maxmemory-policy")
        .arg("noeviction")
        .query_async(&mut connection)
        .await
        .unwrap();
    assert_eq!(policy, "OK");
    let memory: String = cmd("CONFIG")
        .arg("SET")
        .arg("maxmemory")
        .arg("1")
        .query_async(&mut connection)
        .await
        .unwrap();
    assert_eq!(memory, "OK");
    assert!(matches!(
        shared.write(&key, "{}".to_owned(), 600).await,
        Err(LoginError::Unavailable)
    ));
    let response = post(&state, COMPLETE, FORM).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!text(response).await.is_empty());
    assert!(!state.stores.load(ID).await.unwrap().user_code_verified);
}
