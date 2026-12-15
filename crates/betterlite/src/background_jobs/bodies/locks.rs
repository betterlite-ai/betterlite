use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::queues::pod_lock::owner::PodId;
use betterlite_db::queues::pod_lock::{
    LockCache, LockCacheError, LockScript, NoPodLockEventSink, PodLockManager,
};
use betterlite_db::spend_retention::runner::error::LockReleaseError;
use betterlite_db::spend_retention::runner::lock::CleanupLock;
use betterlite_server_management::key_rotation::ports::RotationLock;
use betterlite_server_management::ui_session_cleanup::error::CleanupLockError;
use betterlite_server_management::ui_session_cleanup::ports::SessionCleanupLock;
use uuid::Uuid;

use super::super::ports::SpendLockManager;

const LOCK_KEY_PREFIX: &str = "cronjob_lock:";
const DENIED_OWNER: &str = "another_pod";

pub(super) struct SharedLockCache {
    pub(super) shared: Arc<dyn SpendLockManager>,
    pub(super) owners: Mutex<BTreeMap<String, String>>,
}

impl LockCache for SharedLockCache {
    fn get_owner(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, LockCacheError>> + Send {
        let owners = self.owners.lock().unwrap_or_else(PoisonError::into_inner);
        ready(Ok(owners.get(key).map(|owner| owner.as_bytes().to_vec())))
    }

    async fn set_owner_if_absent(
        &self,
        key: &str,
        owner: &str,
        ttl_seconds: i64,
    ) -> Result<bool, LockCacheError> {
        let acquired = self
            .shared
            .acquire_lock(
                key.strip_prefix(LOCK_KEY_PREFIX).unwrap_or(key),
                Some(ttl_seconds),
                true,
            )
            .await;
        let denied = acquired == Some(false);
        let mut owners = self.owners.lock().unwrap_or_else(PoisonError::into_inner);
        let stored_owner = if denied { DENIED_OWNER } else { owner };
        owners.insert(key.to_owned(), stored_owner.to_owned());
        drop(owners);
        Ok(!denied)
    }

    async fn delete(&self, key: &str) -> Result<i64, LockCacheError> {
        self.shared
            .release_lock(key.strip_prefix(LOCK_KEY_PREFIX).unwrap_or(key))
            .await;
        let mut owners = self.owners.lock().unwrap_or_else(PoisonError::into_inner);
        let removed = owners.remove(key).is_some();
        drop(owners);
        Ok(i64::from(removed))
    }

    fn compare_and_delete_script(&self) -> Option<Arc<dyn LockScript>> {
        None
    }
}

pub(super) fn shared_budget_manager(
    shared: Arc<dyn SpendLockManager>,
) -> Option<Arc<PodLockManager<SharedLockCache>>> {
    let pod_id = PodId::try_from(Uuid::new_v4()).ok()?;
    Some(Arc::new(PodLockManager::new(
        Some(Arc::new(SharedLockCache {
            shared,
            owners: Mutex::new(BTreeMap::new()),
        })),
        0,
        Arc::new(NoPodLockEventSink),
        pod_id,
    )))
}

pub(super) struct SharedRotationLock {
    pub(super) shared: Arc<dyn SpendLockManager>,
}

#[async_trait]
impl RotationLock for SharedRotationLock {
    fn has_cache(&self) -> bool {
        true
    }

    async fn acquire(&self, cronjob_id: &str, ttl: i64) -> Option<bool> {
        self.shared
            .acquire_lock(cronjob_id, Some(ttl), true)
            .await
            .or(Some(true))
    }

    async fn release(&self, cronjob_id: &str) {
        self.shared.release_lock(cronjob_id).await;
    }
}

pub(super) struct SharedSessionCleanupLock {
    pub(super) shared: Arc<dyn SpendLockManager>,
}

#[async_trait]
impl SessionCleanupLock for SharedSessionCleanupLock {
    fn has_cache(&self) -> bool {
        true
    }

    async fn acquire(&self, cronjob_id: &str) -> Result<Option<bool>, CleanupLockError> {
        Ok(self
            .shared
            .acquire_lock(cronjob_id, None, true)
            .await
            .or(Some(true)))
    }

    async fn release(&self, cronjob_id: &str) -> Result<(), CleanupLockError> {
        self.shared.release_lock(cronjob_id).await;
        Ok(())
    }
}

pub(super) struct SharedCleanupJobLock {
    pub(super) shared: Arc<dyn SpendLockManager>,
}

impl CleanupLock for SharedCleanupJobLock {
    fn redis_backed(&self) -> bool {
        true
    }

    async fn acquire(&self, cronjob_id: &str) -> Option<bool> {
        self.shared
            .acquire_lock(cronjob_id, None, true)
            .await
            .or(Some(true))
    }

    async fn release(&self, cronjob_id: &str) -> Result<(), LockReleaseError> {
        self.shared.release_lock(cronjob_id).await;
        Ok(())
    }
}
