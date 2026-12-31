use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use uuid::Uuid;

use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;

#[derive(Default)]
pub(crate) struct UploadHandoff<T> {
    pub(crate) files: Mutex<BTreeMap<String, Arc<T>>>,
}

// The route owns this guard across the entire fallback walk, including cancellation.
pub(crate) struct UploadGuard<'call, T> {
    pub(crate) handoff: &'call UploadHandoff<T>,
    pub(crate) key: String,
}

impl<T> UploadHandoff<T> {
    pub(crate) fn insert(&self, call_id: &str, uploads: T) -> UploadGuard<'_, T> {
        let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
        // Keep concurrent requests with the same caller-supplied id independent.
        let mut key = call_id.to_owned();
        while files.contains_key(&key) {
            key = Uuid::new_v4().to_string();
        }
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
        let mut files = self
            .handoff
            .files
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        files.remove(&self.key);
    }
}
