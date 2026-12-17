use std::cmp::Reverse;

use chrono::{DateTime, FixedOffset};
use indexmap::{IndexMap, IndexSet};

use super::{AdmissionEntry, AdmissionState, MAX_RECEIPTS, Receipt, ReleasedAdmission, expiry};

pub(super) fn record_receipt(
    receipts: &mut IndexMap<String, Receipt>,
    call_id: String,
    now: DateTime<FixedOffset>,
) {
    let expires_at = expiry(now);
    let recorded = receipts.entry(call_id).or_insert(Receipt {
        count: 0_usize,
        expires_at,
    });
    recorded.count = recorded.count.saturating_add(1_usize);
    recorded.expires_at = expires_at;
    if receipts.len() > MAX_RECEIPTS {
        drop(receipts.shift_remove_index(0));
    }
}

pub(super) fn consume_receipt(receipts: &mut IndexMap<String, Receipt>, call_id: &str) -> bool {
    let Some(entry) = receipts.get_mut(call_id) else {
        return false;
    };
    entry.count = entry.count.saturating_sub(1_usize);
    let exhausted = entry.count == 0_usize;
    if exhausted {
        drop(receipts.shift_remove(call_id));
    }
    true
}

pub(super) fn record_finished(finished: &mut IndexSet<String>, token: String) {
    let _inserted = finished.insert(token);
    if finished.len() > MAX_RECEIPTS {
        drop(finished.shift_remove_index(0));
    }
}

pub(super) fn release_at(
    state: &mut AdmissionState,
    position: usize,
    now: DateTime<FixedOffset>,
) -> Option<ReleasedAdmission> {
    let (token, entry) = state.entries.shift_remove_index(position)?;
    record_finished(&mut state.finished, token);
    let call_id = entry.call_id;
    if let Some(call_id) = call_id {
        record_receipt(&mut state.failures, call_id, now);
    }
    Some(ReleasedAdmission {
        counter_key: entry.user_api_key,
        global_cap: entry.global_cap,
    })
}

pub(super) fn matching_entry(
    entries: &IndexMap<String, AdmissionEntry>,
    call_id: Option<&str>,
    user_api_key: Option<&str>,
    global_cap: Option<i64>,
    allow_identity_fallback: bool,
) -> Option<usize> {
    let exact = call_id.is_some_and(|known| {
        entries
            .values()
            .any(|entry| entry.call_id.as_deref() == Some(known))
    });
    let candidates = entries.iter().enumerate().filter(|(_, entry)| {
        if exact {
            entry.call_id.as_deref() == call_id
        } else {
            allow_identity_fallback && entry.user_api_key.as_deref() == user_api_key
        }
    });
    candidates
        .min_by_key(|(position, entry)| {
            let identity_mismatch = entry.user_api_key.as_deref() != user_api_key;
            let global_mismatch = global_cap.is_some_and(|limit| entry.global_cap != Some(limit));
            (identity_mismatch, global_mismatch, Reverse(*position))
        })
        .map(|(position, _)| position)
}
