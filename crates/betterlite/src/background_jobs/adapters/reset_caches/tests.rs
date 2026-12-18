#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::auth_cache::{AuthCache, WriteOptions, gateway_cache};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock;
use betterlite_cache::dual_cache::{
    CacheOptions, DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE,
};
use betterlite_db::budget_reset_policy::cache_invalidation::ResetCache as _;
use betterlite_models::decisions::Json;

use super::ResetCaches;

const KEY_OBJECT: &str = "abababababababababababababababababababababababababababababababab";

fn memory() -> Arc<LocalMemoryOps> {
    let clock: Clock = Arc::new(|| 1_000.0_f64);
    Arc::new(LocalMemoryOps::new(1024_i64, clock).unwrap())
}

const SETTINGS: DualCacheSettings = DualCacheSettings {
    default_in_memory_ttl: Some(600.0_f64),
    default_redis_ttl: None,
    batch_cache_expiry: None,
    max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
    redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
};

// The gateway's spend counter cache and user_api_key_cache without Redis, the shape the flush parts hold.
pub(crate) fn memory_caches() -> ResetCaches {
    ResetCaches {
        spend_counters: Arc::new(DualCache::new(memory(), None, SETTINGS)),
        user_api_keys: Arc::new(gateway_cache(memory(), memory(), None, SETTINGS, 600.0_f64)),
    }
}

pub(crate) async fn cache_user_api_key(cache: &AuthCache<DualCache<LocalMemoryOps>>, key: &str) {
    cache
        .async_set(Some(key), &"cached".to_owned(), WriteOptions::default())
        .await
        .unwrap();
    assert!(cache.async_get(key, true).await.is_some());
}

async fn count_spend(caches: &ResetCaches, key: &str) {
    caches
        .spend_counters
        .async_set_cache(key, &Json::Text("1.5".to_owned()), CacheOptions::default())
        .await;
}

#[tokio::test]
async fn reset_caches_delete_spend_counters() {
    let caches = memory_caches();
    count_spend(&caches, "spend:key:k1").await;
    count_spend(&caches, "spend:team:t1").await;
    count_spend(&caches, "spend:user:u1").await;
    let keys = ["spend:key:k1".to_owned(), "spend:team:t1".to_owned()];
    caches.delete_spend_counters(&keys).await.unwrap();
    assert_eq!(
        caches
            .spend_counters
            .async_get_cache("spend:key:k1", true)
            .await,
        None
    );
    assert_eq!(
        caches
            .spend_counters
            .async_get_cache("spend:team:t1", true)
            .await,
        None
    );
    assert_eq!(
        caches
            .spend_counters
            .async_get_cache("spend:user:u1", true)
            .await,
        Some(Json::Text("1.5".to_owned()))
    );
}

#[tokio::test]
async fn reset_caches_delete_user_api_keys() {
    let caches = memory_caches();
    cache_user_api_key(&caches.user_api_keys, "team_membership:u1:t1").await;
    cache_user_api_key(&caches.user_api_keys, KEY_OBJECT).await;
    cache_user_api_key(&caches.user_api_keys, "project_id:p1").await;
    cache_user_api_key(&caches.user_api_keys, "team_membership:u2:t1").await;
    let keys = [
        "team_membership:u1:t1".to_owned(),
        KEY_OBJECT.to_owned(),
        "project_id:p1".to_owned(),
    ];
    caches.delete_user_api_keys(&keys).await.unwrap();
    assert_eq!(
        caches
            .user_api_keys
            .async_get("team_membership:u1:t1", true)
            .await,
        None
    );
    assert_eq!(caches.user_api_keys.async_get(KEY_OBJECT, true).await, None);
    assert_eq!(
        caches.user_api_keys.async_get("project_id:p1", true).await,
        None
    );
    assert!(
        caches
            .user_api_keys
            .async_get("team_membership:u2:t1", true)
            .await
            .is_some()
    );
}
