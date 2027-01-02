use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Mutex, PoisonError};

use betterlite_rate_limit::request_stash::RequestStashSlot;

use super::loggers::SuccessUsage;

// one stash per litellm_call_id, kept until every callback that reads it has settled the request
#[derive(Default)]
pub struct RequestStashes {
    entries: Mutex<BTreeMap<String, StashEntry>>,
}

impl fmt::Debug for RequestStashes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        formatter
            .debug_struct("RequestStashes")
            .field("count", &entries.len())
            .finish_non_exhaustive()
    }
}

struct StashEntry {
    stream: Option<Box<SuccessUsage>>,
    slot: RequestStashSlot,
    success_hook: bool,
    success_logger: bool,
}

impl RequestStashes {
    // the pre-call hook inserts the request's slot; a repeated claim of one call id shares it
    #[must_use]
    pub fn claim(&self, call_id: Option<&str>) -> RequestStashSlot {
        let Some(id) = call_id else {
            return RequestStashSlot::default();
        };
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = entries.get(id) {
            return entry.slot.clone();
        }
        let slot = RequestStashSlot::default();
        let _stash = slot.claim_for_call_id(Some(id));
        let _inserted = entries.insert(
            id.to_owned(),
            StashEntry {
                slot: slot.clone(),
                stream: None,
                success_hook: false,
                success_logger: false,
            },
        );
        slot
    }

    #[must_use]
    pub fn slot(&self, call_id: Option<&str>) -> RequestStashSlot {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        call_id
            .and_then(|id| entries.get(id))
            .map_or_else(RequestStashSlot::default, |entry| entry.slot.clone())
    }

    #[must_use]
    pub fn remove(&self, call_id: Option<&str>) -> RequestStashSlot {
        let Some(id) = call_id else {
            return RequestStashSlot::default();
        };
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries
            .remove(id)
            .map(|entry| entry.slot)
            .unwrap_or_default()
    }

    pub(super) fn set_stream_usage(&self, id: &str, usage: SuccessUsage) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = entries.get_mut(id) {
            entry.stream = Some(Box::new(usage));
        }
    }

    pub(super) fn take_stream_usage(&self, id: &str) -> Option<SuccessUsage> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.get_mut(id)?.stream.take().map(|usage| *usage)
    }

    pub fn finish_success(&self, call_id: Option<&str>, hook_side: bool) {
        let Some(id) = call_id else {
            return;
        };
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = entries.get_mut(id) else {
            return;
        };
        if hook_side {
            entry.success_hook = true;
        } else {
            entry.success_logger = true;
        }
        if entry.success_hook && entry.success_logger {
            let _removed = entries.remove(id);
        }
    }
}

mod tests;
