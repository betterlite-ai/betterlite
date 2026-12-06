use std::sync::{Mutex, MutexGuard};

use crate::model_group_data::ports::ModelAccessGroupCache;

// a poisoned lock only means another test panicked while holding it; the recorded keys stay readable
pub fn lock<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    match lock.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

// the auth cache as the budget writes see it: every eviction is kept in call order.
#[derive(Debug, Default)]
pub struct RecordingCache {
    evictions: Mutex<Vec<Vec<String>>>,
}

impl RecordingCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn evictions(&self) -> Vec<Vec<String>> {
        let evictions = lock(&self.evictions);
        evictions.clone()
    }
}

impl ModelAccessGroupCache for RecordingCache {
    async fn evict_group_cache_keys(&self, cache_keys: &[String]) {
        let mut evictions = lock(&self.evictions);
        evictions.push(cache_keys.to_vec());
    }
}

// a cache whose eviction drops the keys on the floor, the best-effort failure evict_and_broadcast swallows
#[derive(Debug, Default)]
pub struct FailingCache;

impl ModelAccessGroupCache for FailingCache {
    async fn evict_group_cache_keys(&self, _cache_keys: &[String]) {}
}
