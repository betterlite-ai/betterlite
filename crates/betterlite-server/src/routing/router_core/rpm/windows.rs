use std::sync::Arc;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_models::decisions::Json;
use betterlite_router::usage_routing::window::{Counts, UsageWindows, WindowError};
use serde_json::Number;

mod tests;

// the group's minute windows in the router cache
pub struct CacheWindows {
    pub cache: Arc<DualCache<LocalMemoryOps>>,
    // the rpm pre-call check reads with local_only=True, while LowestTPMLoggingHandler reads and writes both tiers
    pub local_only: bool,
}

impl UsageWindows for CacheWindows {
    // a missing key or a value that is no map reads cold, as `get_cache(...) or {}` does; an entry that is no integer count is left out
    fn read(&self, key: &str) -> Result<Option<Counts>, WindowError> {
        let Some(Json::Object(entries)) = self.cache.get_cache(key, self.local_only) else {
            return Ok(None);
        };
        let counts = entries
            .iter()
            .filter_map(|(id, count)| {
                let Json::Number(number) = count else {
                    return None;
                };
                Some((id.clone(), number.as_i64()?))
            })
            .collect();
        Ok(Some(counts))
    }

    fn write(&self, key: &str, counts: &Counts, ttl_seconds: i64) -> Result<(), WindowError> {
        let entries = counts
            .iter()
            .map(|(id, count)| (id.clone(), Json::Number(Number::from(*count))))
            .collect();
        let ttl = f64::from(i32::try_from(ttl_seconds).unwrap_or(i32::MAX));
        self.cache.set_cache(
            key,
            &Json::Object(entries),
            CacheOptions {
                ttl: Some(ttl),
                local_only: self.local_only,
                refresh_ttl: false,
            },
        );
        Ok(())
    }
}
