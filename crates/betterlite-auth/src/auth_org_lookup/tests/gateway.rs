use std::sync::Arc;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};

use super::support::{cached_project, org_row, project_row};
use crate::auth_cache::gateway_cache;
use crate::auth_org_lookup::ports::{GatewayOrgCache, OrgCache as _};

fn memory() -> Arc<LocalMemoryOps> {
    let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| 100.0_f64);
    Arc::new(LocalMemoryOps::new(1024, clock).expect("the local memory tier builds"))
}

const fn settings() -> DualCacheSettings {
    DualCacheSettings {
        default_in_memory_ttl: None,
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    }
}

fn cache() -> GatewayOrgCache<DualCache<LocalMemoryOps>> {
    GatewayOrgCache {
        cache: Arc::new(gateway_cache(
            memory(),
            memory(),
            None,
            settings(),
            60.0_f64,
        )),
    }
}

#[tokio::test]
async fn gateway_org_cache_org_round_trip() {
    let cache = cache();
    assert!(cache.read_org("org_id:o1", false).await.unwrap().is_none());
    let org = org_row("o1", Some("acme"), "b1");
    cache.write_org("org_id:o1", &org, 5.0_f64).await.unwrap();
    let read = cache
        .read_org("org_id:o1", false)
        .await
        .unwrap()
        .expect("the org comes back from the cache");
    assert_eq!(read.organization_id.as_deref(), Some("o1"));
    assert_eq!(read.organization_alias.as_deref(), Some("acme"));
    assert_eq!(read.budget_id, "b1");
    assert_eq!(
        cache.management_ttl().to_bits(),
        60.0_f64.to_bits(),
        "the fallback TTL is the management TTL while no memory TTL is set"
    );
}

#[tokio::test]
async fn gateway_org_cache_project_round_trip() {
    let cache = cache();
    let project = cached_project(project_row("p1", Some("1.0")));
    assert_eq!(cache.read_project("project_id:p1").await.unwrap(), None);
    cache
        .write_project("project_id:p1", &project, 60.0_f64)
        .await
        .unwrap();
    assert_eq!(
        cache.read_project("project_id:p1").await.unwrap(),
        Some(project)
    );
    assert!(
        cache.read_org("org_id:o1", false).await.unwrap().is_none(),
        "the two objects use separate keys"
    );
}
