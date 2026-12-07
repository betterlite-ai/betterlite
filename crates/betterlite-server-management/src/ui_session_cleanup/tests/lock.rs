use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_db::queues::pod_lock::owner::PodId;
use betterlite_db::queues::pod_lock::{
    LockCache, LockCacheError, LockScript, NoPodLockEventSink, PodLockManager,
};
use uuid::Uuid;

use crate::ui_session_cleanup::CLEANUP_JOB_NAME;
use crate::ui_session_cleanup::lock::PodLockCleanupLock;
use crate::ui_session_cleanup::ports::SessionCleanupLock as _;

#[derive(Default)]
struct LeaseCache {
    leases: Mutex<BTreeMap<String, String>>,
    ttls: Mutex<Vec<i64>>,
    deletes: Mutex<Vec<String>>,
}

impl LeaseCache {
    fn owner(&self, key: &str) -> Option<String> {
        self.leases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    fn ttls(&self) -> Vec<i64> {
        self.ttls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn deletes(&self) -> Vec<String> {
        self.deletes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl LockCache for LeaseCache {
    fn get_owner(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, LockCacheError>> + Send {
        let owner = self.owner(key);
        ready(Ok(owner.map(String::into_bytes)))
    }

    fn set_owner_if_absent(
        &self,
        key: &str,
        owner: &str,
        ttl_seconds: i64,
    ) -> impl Future<Output = Result<bool, LockCacheError>> + Send {
        self.ttls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ttl_seconds);
        let mut leases = self.leases.lock().unwrap_or_else(PoisonError::into_inner);
        let acquired = match leases.entry(key.to_owned()) {
            Entry::Vacant(entry) => {
                entry.insert(owner.to_owned());
                true
            }
            Entry::Occupied(_) => false,
        };
        drop(leases);
        ready(Ok(acquired))
    }

    fn delete(&self, key: &str) -> impl Future<Output = Result<i64, LockCacheError>> + Send {
        self.deletes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(key.to_owned());
        let removed = self
            .leases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)
            .is_some();
        ready(Ok(i64::from(removed)))
    }

    fn compare_and_delete_script(&self) -> Option<Arc<dyn LockScript>> {
        None
    }
}

fn pod_id() -> PodId {
    let uuid = Uuid::try_parse("00000000-0000-4000-8000-000000000000").unwrap();
    PodId::try_from(uuid).unwrap()
}

fn lease_key() -> String {
    format!("cronjob_lock:{CLEANUP_JOB_NAME}")
}

#[tokio::test]
async fn pod_lock_adapter_lease() {
    let cache = Arc::new(LeaseCache::default());
    let manager = PodLockManager::new(
        Some(Arc::clone(&cache)),
        60,
        Arc::new(NoPodLockEventSink),
        pod_id(),
    );
    let lock = PodLockCleanupLock { manager: &manager };
    assert!(lock.has_cache());
    assert_eq!(lock.acquire(CLEANUP_JOB_NAME).await.unwrap(), Some(true));
    assert_eq!(lock.acquire(CLEANUP_JOB_NAME).await.unwrap(), Some(true));
    assert_eq!(cache.ttls(), vec![60, 60]);
    lock.release(CLEANUP_JOB_NAME).await.unwrap();
    assert_eq!(cache.deletes(), vec![lease_key()]);
    assert_eq!(cache.owner(&lease_key()), None);
}

#[tokio::test]
async fn pod_lock_adapter_without_cache() {
    let manager: PodLockManager<LeaseCache> =
        PodLockManager::new(None, 60, Arc::new(NoPodLockEventSink), pod_id());
    let lock = PodLockCleanupLock { manager: &manager };
    assert!(!lock.has_cache());
    assert_eq!(lock.acquire(CLEANUP_JOB_NAME).await.unwrap(), None);
    lock.release(CLEANUP_JOB_NAME).await.unwrap();
}
