use std::sync::Arc;

use super::store::store;
use super::support::{TestClock, healthy, snapshot, unhealthy, unhealthy_ids};
use crate::cooldown_state::health::{CACHE_KEY, DeploymentHealthCache, HealthSnapshot};
use crate::cooldown_state::health_store::StoreHealth;
use crate::cooldown_state::shared::SharedHealth;
use crate::routing_state_store::test_support::FakeRedis;

fn stored(redis: &FakeRedis, key: &str) -> Option<(HealthSnapshot, i64)> {
    let (bytes, ttl) = redis.raw(key)?;
    Some((serde_json::from_slice(&bytes).unwrap(), ttl))
}

#[tokio::test]
async fn health_store_snapshot_written_by_one_cache_is_read_by_another() {
    let redis = FakeRedis::start().await;
    let clock = TestClock::new();
    let first = StoreHealth {
        store: Some(store(&redis, 5, None)),
    };
    let second = StoreHealth {
        store: Some(store(&redis, 5, None)),
    };
    let writer = DeploymentHealthCache::new(10.0, Arc::new(first), clock.handle());
    let reader = DeploymentHealthCache::new(10.0, Arc::new(second), clock.handle());
    clock.set(1.0);
    let states = snapshot(&[("a", unhealthy(1.0)), ("b", healthy(1.0))]);
    writer.set_states(&states).await.unwrap();
    assert_eq!(reader.unhealthy().await, unhealthy_ids(&["a"]));
    assert_eq!(stored(&redis, CACHE_KEY), Some((states, 15)));
}

#[tokio::test]
async fn health_store_namespace_prefixes_the_snapshot_key() {
    let redis = FakeRedis::start().await;
    let shared = StoreHealth {
        store: Some(store(&redis, 5, Some("ns"))),
    };
    let states = snapshot(&[("a", unhealthy(1.0))]);
    shared.write(&states, 15.0_f64).await;
    assert!(redis.raw(CACHE_KEY).is_none());
    let namespaced = format!("ns:{CACHE_KEY}");
    assert_eq!(stored(&redis, &namespaced), Some((states.clone(), 15)));
    assert_eq!(shared.read().await, Some(states));
}

#[tokio::test]
async fn health_store_text_that_is_not_a_snapshot_reads_as_none() {
    let redis = FakeRedis::start().await;
    let clock = TestClock::new();
    let shared = StoreHealth {
        store: Some(store(&redis, 5, None)),
    };
    let cache = DeploymentHealthCache::new(10.0, Arc::new(shared), clock.handle());
    cache
        .set_states(&snapshot(&[("a", unhealthy(0.0))]))
        .await
        .unwrap();
    redis.seed(CACHE_KEY, b"not a snapshot", 15);
    let reader = StoreHealth {
        store: Some(store(&redis, 5, None)),
    };
    assert_eq!(reader.read().await, None);
    clock.set(1.0);
    cache
        .set_states(&snapshot(&[("b", unhealthy(1.0))]))
        .await
        .unwrap();
    let merged = snapshot(&[("a", unhealthy(0.0)), ("b", unhealthy(1.0))]);
    assert_eq!(stored(&redis, CACHE_KEY), Some((merged, 15)));
}

#[tokio::test]
async fn health_store_without_a_store_keeps_the_snapshot_in_memory() {
    let clock = TestClock::new();
    let shared: Arc<dyn SharedHealth> = Arc::new(StoreHealth { store: None });
    let cache = DeploymentHealthCache::new(10.0, Arc::clone(&shared), clock.handle());
    cache
        .set_states(&snapshot(&[("a", unhealthy(0.0))]))
        .await
        .unwrap();
    assert_eq!(shared.read().await, None);
    assert_eq!(cache.local_expiry(), Some(15.0_f64));
    assert_eq!(cache.unhealthy().await, unhealthy_ids(&["a"]));
}

#[tokio::test]
async fn health_store_failed_write_keeps_the_memory_copy() {
    let redis = FakeRedis::start().await;
    let shared = StoreHealth {
        store: Some(store(&redis, 5, None)),
    };
    redis.set_down(true);
    let clock = TestClock::new();
    let cache = DeploymentHealthCache::new(10.0, Arc::new(shared), clock.handle());
    cache
        .set_states(&snapshot(&[("a", unhealthy(0.0))]))
        .await
        .unwrap();
    redis.set_down(false);
    assert!(redis.raw(CACHE_KEY).is_none());
    assert_eq!(cache.unhealthy().await, unhealthy_ids(&["a"]));
}

#[tokio::test]
async fn health_store_unavailable_and_open_breaker_reads_answer_none() {
    let redis = FakeRedis::start().await;
    let shared = StoreHealth {
        store: Some(store(&redis, 1, None)),
    };
    redis.set_down(true);
    assert_eq!(shared.read().await, None);
    assert_eq!(shared.read().await, None);
}
