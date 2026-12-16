use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::clock::LegacyClock;
use chrono::{DateTime, Duration, FixedOffset};
use indexmap::IndexMap;
use uuid::Uuid;

pub(super) const ADMISSION_METADATA_KEY: &str = "_betterlite_legacy_parallel_admission";
pub(super) const ADMISSION_TTL_SECONDS: i64 = 86_400;
pub(super) const MAX_ADMISSIONS: usize = 1024;

const TOKEN_FIELD: &str = "token";

struct AdmissionEntry {
    call_id: Option<String>,
    expires_at: DateTime<FixedOffset>,
}

struct SuccessReceipt {
    count: usize,
    expires_at: DateTime<FixedOffset>,
}

#[derive(Default)]
struct AdmissionState {
    entries: IndexMap<String, AdmissionEntry>,
    receipts: IndexMap<String, SuccessReceipt>,
}

pub(super) struct LegacyAdmissions {
    state: Mutex<AdmissionState>,
    clock: Arc<dyn LegacyClock>,
}

impl LegacyAdmissions {
    pub(super) fn new(clock: Arc<dyn LegacyClock>) -> Self {
        Self {
            state: Mutex::new(AdmissionState::default()),
            clock,
        }
    }

    pub(super) fn admit(&self, call_id: Option<&str>) -> String {
        let now = self.clock.now();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        prune(&mut state, now);
        let token = Uuid::new_v4().to_string();
        let expires_at = now
            .checked_add_signed(Duration::seconds(ADMISSION_TTL_SECONDS))
            .unwrap_or(now);
        let _previous = state.entries.insert(
            token.clone(),
            AdmissionEntry {
                call_id: call_id.map(str::to_owned),
                expires_at,
            },
        );
        if state.entries.len() > MAX_ADMISSIONS {
            drop(state.entries.shift_remove_index(0));
        }
        token
    }

    pub(super) fn finish_success_hook(&self, token: Option<&str>) {
        let Some(known) = token else {
            return;
        };
        let now = self.clock.now();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        prune(&mut state, now);
        let Some(entry) = state.entries.shift_remove(known) else {
            return;
        };
        let Some(call_id) = entry.call_id else {
            return;
        };
        let duplicated = state
            .entries
            .values()
            .any(|other| other.call_id.as_deref() == Some(call_id.as_str()));
        if !duplicated {
            return;
        }
        let expires_at = now
            .checked_add_signed(Duration::seconds(ADMISSION_TTL_SECONDS))
            .unwrap_or(now);
        if let Some(receipt) = state.receipts.get_mut(&call_id) {
            receipt.count = receipt.count.saturating_add(1);
            receipt.expires_at = expires_at;
            return;
        }
        let _previous = state.receipts.insert(
            call_id,
            SuccessReceipt {
                count: 1_usize,
                expires_at,
            },
        );
        if state.receipts.len() > MAX_ADMISSIONS {
            drop(state.receipts.shift_remove_index(0));
        }
    }

    pub(super) fn finish_success_logger(&self, call_id: Option<&str>) {
        let Some(known) = call_id else {
            return;
        };
        let now = self.clock.now();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        prune(&mut state, now);
        if let Some(receipt) = state.receipts.get_mut(known) {
            receipt.count = receipt.count.saturating_sub(1);
            let exhausted = receipt.count == 0;
            if exhausted {
                drop(state.receipts.shift_remove(known));
            }
            return;
        }
        let mut matched = None;
        for (position, entry) in state.entries.iter().enumerate() {
            if entry.call_id.as_deref() == Some(known) {
                if matched.is_some() {
                    matched = None;
                    break;
                }
                matched = Some(position);
            }
        }
        if let Some(position) = matched {
            drop(state.entries.shift_remove_index(position));
        }
    }

    pub(super) fn finish_failure(&self, token: Option<&str>) -> bool {
        let Some(known) = token else {
            return false;
        };
        let now = self.clock.now();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        prune(&mut state, now);
        state.entries.shift_remove(known).is_some()
    }

    #[must_use]
    pub(super) fn len(&self) -> usize {
        let now = self.clock.now();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        prune(&mut state, now);
        state.entries.len()
    }

    #[must_use]
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn prune(state: &mut AdmissionState, now: DateTime<FixedOffset>) {
    state.entries.retain(|_, entry| entry.expires_at > now);
    state.receipts.retain(|_, receipt| receipt.expires_at > now);
}

pub(super) fn strip_request_token(data: &mut JsonMap) {
    let Some(JsonValue::Object(metadata)) = data.get_mut("metadata") else {
        return;
    };
    let _removed = metadata.remove(ADMISSION_METADATA_KEY);
}

pub(super) fn set_request_token(metadata: &mut JsonMap, token: &str) {
    let mut carrier = JsonMap::new();
    drop(carrier.insert(
        String::from(TOKEN_FIELD),
        JsonValue::String(token.to_owned()),
    ));
    drop(metadata.insert(
        ADMISSION_METADATA_KEY.to_owned(),
        JsonValue::Object(carrier),
    ));
}

#[must_use]
pub(super) fn request_token(data: &JsonMap) -> Option<&str> {
    let Some(JsonValue::Object(metadata)) = data.get("metadata") else {
        return None;
    };
    let Some(JsonValue::Object(carrier)) = metadata.get(ADMISSION_METADATA_KEY) else {
        return None;
    };
    match carrier.get(TOKEN_FIELD) {
        Some(JsonValue::String(token)) => Some(token.as_str()),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => None,
    }
}

#[must_use]
pub(super) fn event_token(metadata: &IndexMap<String, Json>) -> Option<&str> {
    let Some(Json::Object(carrier)) = metadata.get(ADMISSION_METADATA_KEY) else {
        return None;
    };
    match carrier.get(TOKEN_FIELD) {
        Some(Json::Text(token)) => Some(token.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
