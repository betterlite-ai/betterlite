use std::sync::Arc;

use betterlite_auth::auth_cache::{AuthCache, AuthCacheError};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheError};
use betterlite_db::budget_reset_policy::cache_invalidation::{CacheDeleteFuture, ResetCache};

pub(crate) mod tests;

#[derive(Debug, thiserror::Error)]
pub enum ResetCacheError {
    #[error("the spend counter cache entries could not be deleted")]
    SpendCounters(#[source] DualCacheError),
    #[error("the user_api_key_cache entries could not be deleted")]
    UserApiKeys(#[source] AuthCacheError),
}

// The gateway's spend_counter_cache and user_api_key_cache, the two caches a committed spend or a reset leaves stale.
pub struct ResetCaches {
    pub spend_counters: Arc<DualCache<LocalMemoryOps>>,
    pub user_api_keys: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
}

impl ResetCache for ResetCaches {
    type Failure = ResetCacheError;

    fn delete_spend_counters<'cache>(
        &'cache self,
        keys: &'cache [String],
    ) -> CacheDeleteFuture<'cache, ResetCacheError> {
        Box::pin(async move {
            self.spend_counters
                .async_delete_cache_keys(keys)
                .await
                .map_err(ResetCacheError::SpendCounters)
        })
    }

    // AuthCache splits the keys between its key-object and ordinary partitions itself.
    fn delete_user_api_keys<'cache>(
        &'cache self,
        keys: &'cache [String],
    ) -> CacheDeleteFuture<'cache, ResetCacheError> {
        Box::pin(async move {
            self.user_api_keys
                .async_delete_keys(keys)
                .await
                .map_err(ResetCacheError::UserApiKeys)
        })
    }
}
