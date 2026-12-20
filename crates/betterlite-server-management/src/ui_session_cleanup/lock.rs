use async_trait::async_trait;
use betterlite_db::queues::pod_lock::{LockCache, PodLockManager};

use super::error::CleanupLockError;
use super::ports::SessionCleanupLock;

// B070's lease around one cleanup cycle; its acquire and release already log and swallow cache errors
pub struct PodLockCleanupLock<'deps, Cache: LockCache> {
    pub manager: &'deps PodLockManager<Cache>,
}

#[async_trait]
impl<Cache: LockCache> SessionCleanupLock for PodLockCleanupLock<'_, Cache> {
    fn has_cache(&self) -> bool {
        self.manager.cache.is_some()
    }

    async fn acquire(&self, cronjob_id: &str) -> Result<Option<bool>, CleanupLockError> {
        // the source's defaults: no custom ttl and a reentrant holder
        Ok(self.manager.acquire_lock(cronjob_id, None, true).await)
    }

    async fn release(&self, cronjob_id: &str) -> Result<(), CleanupLockError> {
        self.manager.release_lock(cronjob_id).await;
        Ok(())
    }
}
