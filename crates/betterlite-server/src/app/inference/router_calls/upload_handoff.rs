pub(crate) mod executors;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;

pub(crate) struct UploadHandoff<T> {
    next: AtomicU64,
    pub(crate) files: Mutex<BTreeMap<String, Arc<T>>>,
}

// The route owns this guard across the entire fallback walk, including cancellation.
pub(crate) struct UploadGuard<'call, T> {
    pub(crate) handoff: &'call UploadHandoff<T>,
    pub(crate) key: String,
}

impl<T> Default for UploadHandoff<T> {
    fn default() -> Self {
        Self {
            next: AtomicU64::default(),
            files: Mutex::default(),
        }
    }
}

impl<T> UploadHandoff<T> {
    pub(crate) fn insert(&self, call_id: &str, uploads: T) -> UploadGuard<'_, T> {
        // Qualify every key so no caller-supplied id can occupy another request's suffix.
        let serial = self.next.fetch_add(1, Ordering::Relaxed);
        let key = format!("{call_id}:{serial}");
        let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
        files.insert(key.clone(), Arc::new(uploads));
        UploadGuard { handoff: self, key }
    }

    pub(crate) fn get(&self, key: &str) -> Result<Arc<T>, GenericError> {
        let files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
        files
            .get(key)
            .map(Arc::clone)
            .ok_or_else(|| GenericError::from(plain_error("missing upload for the requested file")))
    }
}

impl<T> Drop for UploadGuard<'_, T> {
    fn drop(&mut self) {
        let uploads = &self.handoff.files;
        let mut files = uploads.lock().unwrap_or_else(PoisonError::into_inner);
        files.remove(&self.key);
    }
}
