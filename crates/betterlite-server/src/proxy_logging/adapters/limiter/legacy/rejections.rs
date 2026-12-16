use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_models::decisions::Json;

use super::events;
use super::handler::RATE_LIMIT_REJECTION_MESSAGE;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RejectionSignature {
    message: String,
    code: String,
    headers: BTreeMap<String, String>,
}

impl RejectionSignature {
    #[must_use]
    fn matches(
        &self,
        message: Option<&str>,
        code: Option<&str>,
        headers: Option<&BTreeMap<String, String>>,
    ) -> bool {
        if message.is_some_and(|value| value != self.message.as_str()) {
            return false;
        }
        if code.is_some_and(|value| value != self.code.as_str()) {
            return false;
        }
        if headers.is_some_and(|value| value != &self.headers) {
            return false;
        }
        headers.is_some() || (message.is_some() && code.is_some())
    }
}

#[derive(Default)]
pub(super) struct RejectionLedger {
    pending: Mutex<BTreeMap<RejectionSignature, usize>>,
}

impl RejectionLedger {
    pub(super) fn record(&self, headers: BTreeMap<String, String>) {
        let signature = RejectionSignature {
            message: RATE_LIMIT_REJECTION_MESSAGE.to_owned(),
            code: String::from("429"),
            headers,
        };
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let count = pending.entry(signature).or_insert(0);
        *count = count.saturating_add(1);
        // significant_drop_tightening cannot see that the count reference borrows the guard
        drop(pending);
    }

    #[must_use]
    pub(super) fn consume(&self, payload: &StandardLoggingPayload) -> bool {
        let message = events::failure_message(payload);
        let code = failure_code(payload);
        let headers = additional_headers(payload);
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(signature) = pending
            .keys()
            .find(|signature| signature.matches(message, code, headers.as_ref()))
            .cloned()
        else {
            return false;
        };
        let remove = if let Some(count) = pending.get_mut(&signature) {
            *count = count.saturating_sub(1);
            *count == 0
        } else {
            false
        };
        if remove {
            let _removed = pending.remove(&signature);
        }
        true
    }
}

fn failure_code(payload: &StandardLoggingPayload) -> Option<&str> {
    let information = payload.error_information.as_ref()?;
    match information.error_code.as_ref() {
        Some(Some(code)) => Some(code.as_str()),
        Some(None) | None => None,
    }
}

fn additional_headers(payload: &StandardLoggingPayload) -> Option<BTreeMap<String, String>> {
    let headers = payload.hidden_params.additional_headers.as_ref()?;
    let mut converted = BTreeMap::new();
    for (name, value) in headers {
        if let Some(text) = header_text(value) {
            let _previous = converted.insert(name.clone(), text);
        }
    }
    Some(converted)
}

fn header_text(value: &Json) -> Option<String> {
    match value {
        Json::Text(text) => Some(text.clone()),
        Json::Number(number) => Some(number.to_string()),
        Json::Bool(flag) => Some(flag.to_string()),
        Json::Null | Json::List(_) | Json::Object(_) => None,
    }
}
