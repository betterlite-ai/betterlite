use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

// admitted calls in flight, counted per litellm_call_id so requests that reuse one id keep their own slots
#[derive(Debug, Default)]
pub(super) struct AdmittedCalls {
    pub(super) counts: Mutex<BTreeMap<String, usize>>,
}

impl AdmittedCalls {
    pub(super) fn admit(&self, call_id: &str) {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        let count = counts.entry(call_id.to_owned()).or_insert(0_usize);
        *count = count.saturating_add(1_usize);
    }

    // answers whether the call still held an admission, and settles one of them
    pub(super) fn settle(&self, call_id: &str) -> bool {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(count) = counts.get_mut(call_id) else {
            return false;
        };
        *count = count.saturating_sub(1_usize);
        if *count == 0_usize {
            let _removed = counts.remove(call_id);
        }
        true
    }
}
