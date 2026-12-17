use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

// requests in flight under one litellm_call_id; an entry lives only while one of them is admitted
#[derive(Debug, Default)]
pub(super) struct CallCounts {
    pub(super) admitted: usize,
    pub(super) refused: usize,
}

#[derive(Debug, Default)]
pub(super) struct AdmittedCalls {
    pub(super) counts: Mutex<BTreeMap<String, CallCounts>>,
}

impl AdmittedCalls {
    pub(super) fn admit(&self, call_id: &str) {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = counts.entry(call_id.to_owned()).or_default();
        entry.admitted = entry.admitted.saturating_add(1_usize);
    }

    // a refusal only matters while a request admitted under the same id is in flight
    pub(super) fn refuse(&self, call_id: &str) {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = counts.get_mut(call_id) {
            entry.refused = entry.refused.saturating_add(1_usize);
        }
    }

    pub(super) fn finish(&self, call_id: &str) {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        release_admission(&mut counts, call_id);
    }

    // answers whether the failed request held an admission; a pending refusal under its id is settled first
    pub(super) fn fail(&self, call_id: &str) -> bool {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = counts.get_mut(call_id) else {
            return false;
        };
        if entry.refused > 0_usize {
            entry.refused = entry.refused.saturating_sub(1_usize);
            return false;
        }
        release_admission(&mut counts, call_id);
        true
    }
}

fn release_admission(counts: &mut BTreeMap<String, CallCounts>, call_id: &str) {
    let Some(entry) = counts.get_mut(call_id) else {
        return;
    };
    entry.admitted = entry.admitted.saturating_sub(1_usize);
    if entry.admitted == 0_usize {
        let _removed = counts.remove(call_id);
    }
}
