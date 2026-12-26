use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::routing_state_store::connection::Connection;

use super::support::{TestClock, ids, key, read_at, record, settings};
use crate::cooldown_state::cooldown::CooldownCache;
use crate::cooldown_state::record::CooldownRecord;
use crate::cooldown_state::shared::SharedCooldowns;
use crate::cooldown_state::store::StoreCooldowns;
use crate::redis_failure_policy::Settings as BreakerSettings;
use crate::routing_read_batch::store::ReadWarning;
use crate::routing_state_store::error::StateStoreError;
use crate::routing_state_store::test_support::FakeRedis;
use crate::routing_state_store::{
    BreakerClock, RedisSettings, RoutingStateStore, Settings as StoreSettings,
};

pub(super) fn store(
    server: &FakeRedis,
    failure_threshold: u32,
    namespace: Option<&str>,
) -> Arc<RoutingStateStore> {
    let redis = RedisSettings {
        url: None,
        host: Some("127.0.0.1".to_owned()),
        port: Some(i64::from(server.port())),
        password: None,
        namespace: namespace.map(str::to_owned),
        connection: Connection::default(),
        socket_timeout: 1.0_f64,
        pool_timeout_seconds: 5,
        environment: BTreeMap::new(),
    };
    let breaker = BreakerSettings {
        enabled: true,
        failure_threshold,
        recovery_timeout: Duration::ZERO,
        timeout_min_duration: Duration::from_millis(5_000),
        timeout_log_interval: Duration::from_millis(1_000),
    };
    let clock: BreakerClock = Arc::new(|| Duration::ZERO);
    Arc::new(RoutingStateStore::new(&StoreSettings { redis, breaker }, clock).unwrap())
}

#[tokio::test]
async fn store_record_written_through_store_comes_back_from_batch_read() {
    let redis = FakeRedis::start().await;
    let shared = StoreCooldowns {
        store: Some(store(&redis, 5, None)),
    };
    let written = CooldownRecord {
        exception_received: String::from("rate limited"),
        status_code: String::from("429"),
        timestamp: 10.0,
        cooldown_time: 5.0,
    };
    let entry = key("a");
    shared.write(&entry, &written, 5.9).await;
    let read = shared.batch_read(&[entry]).await;
    assert_eq!(read.values, vec![Some(written.clone())]);
    assert_eq!(read.warning, None);
    let (bytes, ttl) = redis.raw("deployment:a:cooldown").unwrap();
    assert_eq!(ttl, 5);
    assert_eq!(
        serde_json::from_slice::<CooldownRecord>(&bytes).unwrap(),
        written
    );
}

#[tokio::test]
async fn store_namespace_prefixes_written_and_read_keys() {
    let redis = FakeRedis::try_start().await.unwrap();
    let namespaced = StoreCooldowns {
        store: Some(store(&redis, 5, Some("ns"))),
    };
    let value = record(10.0, 5.0);
    let entry = key("a");
    namespaced.write(&entry, &value, 5.0).await;
    assert!(redis.raw("deployment:a:cooldown").is_none());
    let (bytes, ttl) = redis.raw("ns:deployment:a:cooldown").unwrap();
    assert_eq!(ttl, 5);
    let parsed: CooldownRecord = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(parsed, value);
    let encoded = serde_json::to_vec(&value).unwrap();
    redis.seed("ns:deployment:b:cooldown", &encoded, 5);
    let read = namespaced.batch_read(&[key("b")]).await;
    assert_eq!(read.values, vec![Some(value)]);
    assert_eq!(read.warning, None);
}

#[tokio::test]
async fn store_set_json_rejects_a_non_positive_ttl() {
    let redis = FakeRedis::start().await;
    let shared_store = store(&redis, 5, None);
    let entry = key("a");
    let error = shared_store
        .set_json(&entry, &record(0.0, 5.0), Some(0.0_f64))
        .await
        .unwrap_err();
    assert!(matches!(error, StateStoreError::InvalidTtl { seconds } if seconds == 0.0_f64));
    assert!(redis.raw("deployment:a:cooldown").is_none());
}

#[tokio::test]
async fn store_non_record_text_reads_none() {
    let redis = FakeRedis::start().await;
    let shared = StoreCooldowns {
        store: Some(store(&redis, 5, None)),
    };
    redis.seed("deployment:a:cooldown", b"not a record", 5);
    redis.seed("deployment:b:cooldown", br#""just a string""#, 5);
    let read = shared
        .batch_read(&[key("a"), key("b"), key("missing")])
        .await;
    assert_eq!(read.values, vec![None, None, None]);
    assert_eq!(read.warning, None);
}

#[tokio::test]
async fn store_absent_cache_keeps_cooling_in_memory_without_warning() {
    let clock = TestClock::new();
    let shared: Arc<dyn SharedCooldowns> = Arc::new(StoreCooldowns { store: None });
    let cache = CooldownCache::new(&settings(), Arc::clone(&shared), clock.handle());
    clock.set(0.0);
    cache.add("a", "boom", 429, None).await.unwrap();
    assert_eq!(
        cache.local_records(&ids(&["a"])).unwrap(),
        vec![Some(record(0.0, 5.0))]
    );
    let local = read_at(&cache, &clock, 1.0, &["a"]).await;
    assert_eq!(local, vec![Some(record(0.0, 5.0))]);
    let after = read_at(&cache, &clock, 6.0, &["a"]).await;
    assert_eq!(after, vec![None]);
    let direct = shared.batch_read(&[key("a")]).await;
    assert_eq!(direct.values, vec![None]);
    assert_eq!(direct.warning, None);
}

#[tokio::test]
async fn store_local_expiries_answer_the_memory_entry_deadlines() {
    let clock = TestClock::new();
    let shared: Arc<dyn SharedCooldowns> = Arc::new(StoreCooldowns { store: None });
    let cache = CooldownCache::new(&settings(), Arc::clone(&shared), clock.handle());
    clock.set(0.0);
    cache.add("a", "boom", 429, Some(5.0_f64)).await.unwrap();
    cache.add("b", "boom", 429, Some(5.0_f64)).await.unwrap();
    assert_eq!(
        cache.local_expiries(&ids(&["a", "b"])).unwrap(),
        vec![Some(5.0_f64), Some(5.0_f64)]
    );
    clock.set(2.0);
    cache
        .add("a", "boom again", 429, Some(30.0_f64))
        .await
        .unwrap();
    assert_eq!(
        cache.local_expiries(&ids(&["a"])).unwrap(),
        vec![Some(5.0_f64)]
    );
    clock.set(5.0);
    assert_eq!(
        cache.local_expiries(&ids(&["b"])).unwrap(),
        vec![Some(5.0_f64)]
    );
    cache
        .add("a", "boom thrice", 429, Some(30.0_f64))
        .await
        .unwrap();
    assert_eq!(
        cache.local_expiries(&ids(&["a"])).unwrap(),
        vec![Some(35.0_f64)]
    );
    clock.set(5.1);
    assert_eq!(cache.local_expiries(&ids(&["b"])).unwrap(), vec![None]);
}

#[tokio::test]
async fn store_cooldown_added_by_one_cache_is_seen_by_another_after_the_read_interval() {
    let redis = FakeRedis::start().await;
    let shared_store = store(&redis, 5, None);
    let first_clock = TestClock::new();
    let second_clock = TestClock::new();
    let first = CooldownCache::new(
        &settings(),
        Arc::new(StoreCooldowns {
            store: Some(Arc::clone(&shared_store)),
        }),
        first_clock.handle(),
    );
    let second = CooldownCache::new(
        &settings(),
        Arc::new(StoreCooldowns {
            store: Some(Arc::clone(&shared_store)),
        }),
        second_clock.handle(),
    );
    assert_eq!(
        read_at(&second, &second_clock, 0.0, &["a"]).await,
        vec![None]
    );
    first_clock.set(0.0);
    first.add("a", "boom", 429, Some(5.0_f64)).await.unwrap();
    assert_eq!(
        read_at(&second, &second_clock, 0.5, &["a"]).await,
        vec![None]
    );
    assert_eq!(
        read_at(&second, &second_clock, 1.0, &["a"]).await,
        vec![Some(record(0.0, 5.0))]
    );
}

#[tokio::test]
async fn store_redis_failure_keeps_the_memory_entry_and_answers_unavailable() {
    let redis = FakeRedis::start().await;
    let shared_store = store(&redis, 5, None);
    redis.set_down(true);
    let clock = TestClock::new();
    let shared: Arc<dyn SharedCooldowns> = Arc::new(StoreCooldowns {
        store: Some(shared_store),
    });
    let cache = CooldownCache::new(&settings(), Arc::clone(&shared), clock.handle());
    clock.set(0.0);
    cache.add("a", "boom", 429, Some(5.0_f64)).await.unwrap();
    let read = shared.batch_read(&[key("a")]).await;
    assert_eq!(read.values, vec![None]);
    assert_eq!(read.warning, Some(ReadWarning::Unavailable));
    assert_eq!(
        cache.local_records(&ids(&["a"])).unwrap(),
        vec![Some(record(0.0, 5.0))]
    );
}

#[tokio::test]
async fn store_open_breaker_answers_circuit_open_with_empty_values() {
    let redis = FakeRedis::start().await;
    let shared_store = store(&redis, 1, None);
    redis.set_down(true);
    let shared = StoreCooldowns {
        store: Some(shared_store),
    };
    let first = shared.batch_read(&[key("a")]).await;
    assert_eq!(first.warning, Some(ReadWarning::Unavailable));
    let second = shared.batch_read(&[key("a"), key("b")]).await;
    assert_eq!(second.values, vec![None, None]);
    assert_eq!(second.warning, Some(ReadWarning::CircuitOpen));
}
