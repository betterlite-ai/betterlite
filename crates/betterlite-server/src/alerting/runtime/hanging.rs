use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_logging::alert_settings::records::HangingRequestData;
use betterlite_logging::hanging_requests::cache::{HangingCacheFactory, HangingRequestCache};
use betterlite_logging::hanging_requests::clock::Clock;
use indexmap::IndexMap;

struct HangingEntry {
    data: HangingRequestData,
    expires_at: f64,
}

// litellm's InMemoryCache caps this store at DEFAULT_MAX_SIZE_IN_MEMORY and evicts the earliest expiry first
const MAX_HANGING_REQUESTS: usize = 200;

// litellm's InMemoryCache: a read keeps an entry live at its expiry instant, and the earliest expiry sorts first
pub(crate) struct RuntimeHangingCache {
    clock: Clock,
    entries: Mutex<IndexMap<String, HangingEntry>>,
}

impl RuntimeHangingCache {
    fn live_entries_at(&self, now: f64) -> MutexGuard<'_, IndexMap<String, HangingEntry>> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.retain(|_key, entry| entry.expires_at >= now);
        entries
    }
}

#[async_trait]
impl HangingRequestCache for RuntimeHangingCache {
    async fn insert(&self, key: &str, value: &HangingRequestData, ttl: Duration) {
        let now = (self.clock)();
        let expires_at = ttl.as_secs_f64().mul_add(1.0_f64, now);
        let mut entries = self.live_entries_at(now);
        if entries.len() >= MAX_HANGING_REQUESTS {
            entries.sort_by(|_, left, _, right| left.expires_at.total_cmp(&right.expires_at));
            drop(entries.shift_remove_index(0));
        }
        entries.insert(
            key.to_owned(),
            HangingEntry {
                data: value.clone(),
                expires_at,
            },
        );
    }

    async fn get(&self, key: &str) -> Option<HangingRequestData> {
        let now = (self.clock)();
        let entries = self.live_entries_at(now);
        entries.get(key).map(|entry| entry.data.clone())
    }

    async fn oldest_keys(&self, limit: usize) -> Vec<String> {
        let now = (self.clock)();
        let entries = self.live_entries_at(now);
        let mut ordered: Vec<(String, f64)> = entries
            .iter()
            .map(|(key, entry)| (key.clone(), entry.expires_at))
            .collect();
        drop(entries);
        ordered.sort_by(|(_left_key, left), (_right_key, right)| left.total_cmp(right));
        ordered
            .into_iter()
            .take(limit)
            .map(|(key, _expires_at)| key)
            .collect()
    }

    fn remove(&self, key: &str) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shift_remove(key);
    }

    async fn replace(&self, key: &str, value: &HangingRequestData) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = entries.get_mut(key) {
            entry.data = value.clone();
        }
    }
}

pub(crate) struct RuntimeHangingCacheFactory {
    pub(crate) clock: Clock,
}

impl HangingCacheFactory for RuntimeHangingCacheFactory {
    fn create(&self, _ttl: Duration) -> Arc<dyn HangingRequestCache> {
        Arc::new(RuntimeHangingCache {
            clock: Arc::clone(&self.clock),
            entries: Mutex::new(IndexMap::new()),
        })
    }
}
