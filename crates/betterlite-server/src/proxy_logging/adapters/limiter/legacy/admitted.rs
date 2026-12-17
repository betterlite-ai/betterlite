use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::{Mutex, PoisonError};

// a callback that never comes leaves its id behind, so past this many ids the oldest admission is forgotten
pub(super) const MAX_TRACKED_CALLS: usize = 10_000;

#[derive(Debug, Default)]
pub(super) struct CallCounts {
    pub(super) admitted: usize,
    pub(super) refused: usize,
    order: u64,
}

#[derive(Debug, Default)]
pub(super) struct KeyCalls {
    pub(super) named: BTreeMap<String, CallCounts>,
    // MCP prechecks run without litellm_call_id and the tool's logger makes up its own, so no id can find them
    pub(super) unnamed: CallCounts,
}

#[derive(Debug, Default)]
pub(super) struct Ledger {
    pub(super) keys: BTreeMap<String, KeyCalls>,
    tracked: usize,
    admissions: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Settlement {
    Success,
    Failure,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Logged<'call> {
    pub(super) call_id: Option<&'call str>,
    pub(super) tool_call: bool,
    pub(super) settlement: Settlement,
}

#[derive(Debug)]
pub(super) struct AdmittedCalls {
    pub(super) ledger: Mutex<Ledger>,
    pub(super) capacity: usize,
}

impl AdmittedCalls {
    pub(super) fn admit(&self, key: &str, call_id: Option<&str>) {
        let mut guard = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
        let ledger = &mut *guard;
        let order = ledger.admissions;
        ledger.admissions = order.wrapping_add(1_u64);
        let calls = ledger.keys.entry(key.to_owned()).or_default();
        let counts = match call_id {
            None => &mut calls.unnamed,
            Some(known) => match calls.named.entry(known.to_owned()) {
                Entry::Occupied(held) => held.into_mut(),
                Entry::Vacant(fresh) => {
                    ledger.tracked = ledger.tracked.saturating_add(1_usize);
                    fresh.insert(CallCounts {
                        admitted: 0_usize,
                        refused: 0_usize,
                        order,
                    })
                }
            },
        };
        counts.admitted = counts.admitted.saturating_add(1_usize);
        if ledger.tracked > self.capacity {
            let oldest = ledger
                .keys
                .iter()
                .flat_map(|(held_key, held)| {
                    held.named
                        .iter()
                        .map(move |(held_id, held_counts)| (held_counts.order, held_key, held_id))
                })
                .min()
                .map(|(_order, held_key, held_id)| (held_key.clone(), held_id.clone()));
            if let Some((evicted_key, evicted_id)) = oldest {
                ledger.forget(&evicted_key, Some(evicted_id.as_str()));
            }
        }
        drop(guard);
    }

    // a refusal counts only where its failure would land on a request of the same key still in flight
    pub(super) fn refuse(&self, key: &str, call_id: Option<&str>) {
        let mut ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(calls) = ledger.keys.get_mut(key) {
            let counts =
                call_id.map_or(Some(&mut calls.unnamed), |known| calls.named.get_mut(known));
            if let Some(landing) = counts
                && landing.admitted > 0_usize
            {
                landing.refused = landing.refused.saturating_add(1_usize);
            }
        }
        drop(ledger);
    }

    // a failure settles a pending refusal before it releases anything
    pub(super) fn settle(&self, key: &str, logged: Logged<'_>) -> bool {
        let mut ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(calls) = ledger.keys.get_mut(key) else {
            return false;
        };
        let named = logged.call_id.and_then(|known| calls.named.get_mut(known));
        // only an MCP tool call can be the id-less precheck; a late callback of anything else must not free its slot
        let counts = if let Some(found) = named {
            found
        } else if logged.call_id.is_none() || logged.tool_call {
            &mut calls.unnamed
        } else {
            return false;
        };
        if counts.admitted == 0_usize {
            return false;
        }
        if logged.settlement == Settlement::Failure && counts.refused > 0_usize {
            counts.refused = counts.refused.saturating_sub(1_usize);
            return false;
        }
        counts.admitted = counts.admitted.saturating_sub(1_usize);
        if counts.admitted == 0_usize {
            counts.refused = 0_usize;
            ledger.forget(key, logged.call_id);
        }
        drop(ledger);
        true
    }

    // a callback without user_api_key releases no counter, yet its request is over when one key alone holds its id
    pub(super) fn retire(&self, logged: Logged<'_>) {
        let Some(call_id) = logged.call_id else {
            return;
        };
        let ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
        let mut holders = ledger
            .keys
            .iter()
            .filter(|(_held_key, held)| held.named.contains_key(call_id))
            .map(|(held_key, _held)| held_key.clone());
        let only = match (holders.next(), holders.next()) {
            (Some(holder), None) => Some(holder),
            (Some(_), Some(_)) | (None, _) => None,
        };
        drop(ledger);
        if let Some(holder) = only {
            let _settled = self.settle(&holder, logged);
        }
    }
}

impl Ledger {
    fn forget(&mut self, key: &str, call_id: Option<&str>) {
        let Some(calls) = self.keys.get_mut(key) else {
            return;
        };
        if let Some(known) = call_id
            && calls.named.remove(known).is_some()
        {
            self.tracked = self.tracked.saturating_sub(1_usize);
        }
        if calls.named.is_empty() && calls.unnamed.admitted == 0_usize {
            let _emptied = self.keys.remove(key);
        }
    }
}
