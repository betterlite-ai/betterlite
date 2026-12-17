use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

#[derive(Debug, Default)]
pub(super) struct CallCounts {
    pub(super) admitted: usize,
    pub(super) refused: usize,
}

// one api key's requests in flight: by litellm_call_id, and in one bucket for requests that came without an id
#[derive(Debug, Default)]
pub(super) struct KeyCalls {
    pub(super) named: BTreeMap<String, CallCounts>,
    pub(super) unnamed: CallCounts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Settlement {
    Success,
    Failure,
}

#[derive(Debug, Default)]
pub(super) struct AdmittedCalls {
    pub(super) keys: Mutex<BTreeMap<String, KeyCalls>>,
}

impl AdmittedCalls {
    pub(super) fn admit(&self, key: &str, call_id: Option<&str>) {
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        let calls = keys.entry(key.to_owned()).or_default();
        let counts = call_id.map_or(&mut calls.unnamed, |known| {
            calls.named.entry(known.to_owned()).or_default()
        });
        counts.admitted = counts.admitted.saturating_add(1_usize);
        drop(keys);
    }

    // a refusal counts only where its failure would land on a request of the same key still in flight
    pub(super) fn refuse(&self, key: &str, call_id: Option<&str>) {
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(calls) = keys.get_mut(key) {
            let named = call_id.and_then(|known| calls.named.get_mut(known));
            let counts = named.unwrap_or(&mut calls.unnamed);
            if counts.admitted > 0_usize {
                counts.refused = counts.refused.saturating_add(1_usize);
            }
        }
        drop(keys);
    }

    // answers whether the request held an admission; a failure settles a pending refusal first
    pub(super) fn settle(&self, key: &str, call_id: Option<&str>, settlement: Settlement) -> bool {
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(calls) = keys.get_mut(key) else {
            return false;
        };
        let named = call_id.and_then(|known| calls.named.get_mut(known));
        let counts = named.unwrap_or(&mut calls.unnamed);
        if counts.admitted == 0_usize {
            return false;
        }
        if settlement == Settlement::Failure && counts.refused > 0_usize {
            counts.refused = counts.refused.saturating_sub(1_usize);
            return false;
        }
        counts.admitted = counts.admitted.saturating_sub(1_usize);
        if counts.admitted == 0_usize {
            counts.refused = 0_usize;
            if let Some(known) = call_id {
                let _removed = calls.named.remove(known);
            }
        }
        if calls.named.is_empty() && calls.unnamed.admitted == 0_usize {
            let _emptied = keys.remove(key);
        }
        drop(keys);
        true
    }
}
