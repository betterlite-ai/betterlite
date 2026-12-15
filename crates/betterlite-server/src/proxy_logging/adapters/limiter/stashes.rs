use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use betterlite_rate_limit::request_stash::RequestStashSlot;

// one stash per litellm_call_id, kept until every callback that reads it has settled the request
#[derive(Debug, Default)]
pub struct RequestStashes {
    entries: Mutex<BTreeMap<String, StashEntry>>,
}

#[derive(Debug)]
struct StashEntry {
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
                success_hook: false,
                success_logger: false,
            },
        );
        slot
    }

    #[must_use]
    pub fn slot(&self, call_id: Option<&str>) -> RequestStashSlot {
        let Some(id) = call_id else {
            return RequestStashSlot::default();
        };
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries
            .get(id)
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
            .map_or_else(RequestStashSlot::default, |entry| entry.slot)
    }

    pub fn finish_success_hook(&self, call_id: Option<&str>) {
        self.finish_success(call_id, SuccessSide::Hook);
    }

    pub fn finish_success_logger(&self, call_id: Option<&str>) {
        self.finish_success(call_id, SuccessSide::Logger);
    }

    fn finish_success(&self, call_id: Option<&str>, side: SuccessSide) {
        let Some(id) = call_id else {
            return;
        };
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = entries.get_mut(id) else {
            return;
        };
        match side {
            SuccessSide::Hook => entry.success_hook = true,
            SuccessSide::Logger => entry.success_logger = true,
        }
        if entry.success_hook && entry.success_logger {
            let _removed = entries.remove(id);
        }
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }
}

enum SuccessSide {
    Hook,
    Logger,
}
