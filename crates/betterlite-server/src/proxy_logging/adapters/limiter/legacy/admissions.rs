use std::cmp::Reverse;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::clock::LegacyClock;
use betterlite_rate_limit::windowed_admission::SlotIdGenerator;
use chrono::{DateTime, Duration, FixedOffset};
use indexmap::{IndexMap, IndexSet};

pub(super) const ADMISSION_REQUEST_KEY: &str = "_litellm_legacy_parallel_admission";
pub(super) const ADMISSION_TTL_SECONDS: i64 = 86_400;
pub(super) const MAX_RECEIPTS: usize = 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ReleasedAdmission {
    pub(super) user_api_key: Option<String>,
    pub(super) global_cap: Option<i64>,
}

pub(super) struct FailureLoggerQuery<'query> {
    pub(super) call_id: Option<&'query str>,
    pub(super) user_api_key: Option<&'query str>,
    pub(super) global_cap: Option<i64>,
    pub(super) payload_call_id_present: bool,
    pub(super) skip_release: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FailureLoggerOutcome {
    AlreadyReleased,
    Released,
    Missing,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TokenRelease {
    Released(ReleasedAdmission),
    Finished,
    Unknown,
}

struct AdmissionEntry {
    call_id: Option<String>,
    user_api_key: Option<String>,
    global_cap: Option<i64>,
    expires_at: DateTime<FixedOffset>,
}

struct Receipt {
    count: usize,
    expires_at: DateTime<FixedOffset>,
}

#[derive(Default)]
struct AdmissionState {
    entries: IndexMap<String, AdmissionEntry>,
    success: IndexMap<String, Receipt>,
    failures: IndexMap<String, Receipt>,
    finished: IndexSet<String>,
}

pub(super) struct LegacyAdmissions {
    state: Mutex<AdmissionState>,
    clock: Arc<dyn LegacyClock>,
    slot_ids: Arc<dyn SlotIdGenerator>,
}

impl LegacyAdmissions {
    pub(super) fn new(clock: Arc<dyn LegacyClock>, slot_ids: Arc<dyn SlotIdGenerator>) -> Self {
        Self {
            state: Mutex::new(AdmissionState::default()),
            clock,
            slot_ids,
        }
    }

    fn locked(&self, now: DateTime<FixedOffset>) -> MutexGuard<'_, AdmissionState> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        prune(&mut state, now);
        state
    }

    pub(super) fn admit(
        &self,
        call_id: Option<&str>,
        user_api_key: Option<&str>,
        global_cap: Option<i64>,
    ) -> String {
        let now = self.clock.now();
        let mut state = self.locked(now);
        let token = self.slot_ids.next_slot_id();
        let entry = AdmissionEntry {
            call_id: call_id.map(str::to_owned),
            user_api_key: user_api_key.map(str::to_owned),
            global_cap,
            expires_at: expiry(now),
        };
        let _previous = state.entries.insert(token.clone(), entry);
        token
    }

    pub(super) fn finish_success_hook(&self, token: Option<&str>) {
        let Some(known) = token else {
            return;
        };
        let now = self.clock.now();
        let mut state = self.locked(now);
        let Some(entry) = state.entries.shift_remove(known) else {
            return;
        };
        record_finished(&mut state.finished, known.to_owned());
        if let Some(call_id) = entry.call_id {
            record_receipt(&mut state.success, call_id, now);
        }
    }

    pub(super) fn finish_success_logger(&self, call_id: Option<&str>) {
        let Some(known) = call_id else {
            return;
        };
        let mut state = self.locked(self.clock.now());
        if consume_receipt(&mut state.success, known) {
            return;
        }
        let mut matches = state
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.call_id.as_deref() == Some(known))
            .map(|(position, _)| position);
        let (Some(position), None) = (matches.next(), matches.next()) else {
            return;
        };
        if let Some((token, _)) = state.entries.shift_remove_index(position) {
            record_finished(&mut state.finished, token);
        }
    }

    pub(super) fn release_token(
        &self,
        token: Option<&str>,
        call_id: Option<&str>,
        user_api_key: Option<&str>,
    ) -> TokenRelease {
        let Some(known) = token else {
            return TokenRelease::Unknown;
        };
        let now = self.clock.now();
        let mut state = self.locked(now);
        if state.finished.contains(known) {
            return TokenRelease::Finished;
        }
        let Some(position) = state.entries.get_index_of(known) else {
            return TokenRelease::Unknown;
        };
        let Some((_, entry)) = state.entries.get_index(position) else {
            return TokenRelease::Unknown;
        };
        let key_matches = user_api_key.is_none_or(|key| entry.user_api_key.as_deref() == Some(key));
        let id_matches =
            call_id.is_none_or(|id| entry.call_id.as_deref().is_none_or(|at| at == id));
        if !key_matches || !id_matches {
            return TokenRelease::Unknown;
        }
        release_at(&mut state, position, now).map_or(TokenRelease::Unknown, TokenRelease::Released)
    }

    pub(super) fn finish_failure_lookup(
        &self,
        call_id: Option<&str>,
        user_api_key: Option<&str>,
        global_cap: Option<i64>,
    ) -> Option<ReleasedAdmission> {
        let now = self.clock.now();
        let mut state = self.locked(now);
        let position = matching_entry(&state.entries, call_id, user_api_key, global_cap, false)?;
        let (_, entry) = state.entries.get_index(position)?;
        if entry.user_api_key.as_deref() != user_api_key {
            return None;
        }
        release_at(&mut state, position, now)
    }

    pub(super) fn finish_failure_logger(
        &self,
        query: FailureLoggerQuery<'_>,
    ) -> FailureLoggerOutcome {
        let now = self.clock.now();
        let mut state = self.locked(now);
        let call_id = query.call_id;
        if call_id.is_some_and(|id| consume_receipt(&mut state.failures, id)) {
            return FailureLoggerOutcome::AlreadyReleased;
        }
        if query.skip_release {
            return FailureLoggerOutcome::Missing;
        }
        let Some(position) = matching_entry(
            &state.entries,
            query.call_id,
            query.user_api_key,
            query.global_cap,
            query.payload_call_id_present,
        ) else {
            return FailureLoggerOutcome::Missing;
        };
        if release_at(&mut state, position, now).is_none() {
            return FailureLoggerOutcome::Missing;
        }
        FailureLoggerOutcome::Released
    }

    #[must_use]
    pub(super) fn active_count(&self) -> usize {
        self.locked(self.clock.now()).entries.len()
    }
}

fn prune(state: &mut AdmissionState, now: DateTime<FixedOffset>) {
    state.entries.retain(|_, entry| entry.expires_at > now);
    state.success.retain(|_, receipt| receipt.expires_at > now);
    state.failures.retain(|_, receipt| receipt.expires_at > now);
}

fn expiry(now: DateTime<FixedOffset>) -> DateTime<FixedOffset> {
    now.checked_add_signed(Duration::seconds(ADMISSION_TTL_SECONDS))
        .unwrap_or(now)
}

fn record_receipt(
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

fn consume_receipt(receipts: &mut IndexMap<String, Receipt>, call_id: &str) -> bool {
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

fn record_finished(finished: &mut IndexSet<String>, token: String) {
    let _inserted = finished.insert(token);
    if finished.len() > MAX_RECEIPTS {
        drop(finished.shift_remove_index(0));
    }
}

fn release_at(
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
        user_api_key: entry.user_api_key,
        global_cap: entry.global_cap,
    })
}

fn matching_entry(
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

pub(super) fn strip_request_token(data: &mut JsonMap) {
    let _removed = data.remove(ADMISSION_REQUEST_KEY);
}

pub(super) fn set_request_token(data: &mut JsonMap, token: &str) {
    let _previous = data.insert(ADMISSION_REQUEST_KEY.to_owned(), JsonValue::from(token));
}

#[must_use]
pub(super) fn request_token(data: &JsonMap) -> Option<&str> {
    data.get(ADMISSION_REQUEST_KEY).and_then(JsonValue::as_str)
}
