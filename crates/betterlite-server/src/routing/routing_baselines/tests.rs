#![cfg(test)]

use std::sync::Arc;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};

use super::AutoRouterBaselineCache;
use crate::guardrails::callback_caps::traits::{HookOverrides, ProxyCallback as _};

fn memory_usage() -> Arc<DualCache<LocalMemoryOps>> {
    let memory = LocalMemoryOps::new(1_024_i64, Arc::new(|| 0.0_f64)).expect("the memory cache");
    Arc::new(DualCache::new(
        Arc::new(memory),
        None,
        DualCacheSettings {
            default_in_memory_ttl: None,
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: 1_000_usize,
            redis_delete_chunk_size: 1_000_usize,
        },
    ))
}

#[test]
fn autorouter_baseline_cache_is_an_inert_proxy_callback() {
    let callback = AutoRouterBaselineCache(memory_usage());
    assert_eq!(callback.class_name(), "AutoRouterBaselineCache");
    assert_eq!(callback.overrides(), HookOverrides::default());
    assert!(!callback.is_base_logger());
    assert!(!callback.enforces_request_content());
    assert!(!callback.use_native_lifecycle_hooks());
    assert!(callback.guardrail().is_none());
}
