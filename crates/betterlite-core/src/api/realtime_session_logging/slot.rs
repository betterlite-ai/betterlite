use std::sync::{Mutex, PoisonError};

use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_models::decisions::Json;

pub(super) struct LogState {
    pub(super) logging: LoggingState,
    pub(super) correlation: CorrelationContext,
}

// LiteLLM's Logging object is one dict every step writes into; a dispatch owns it here while it runs.
pub(super) struct Slot {
    pub(super) state: Option<LogState>,
    writes: Vec<(String, Json)>,
}

impl Slot {
    pub(super) fn new(logging: LoggingState, correlation: CorrelationContext) -> Self {
        Self {
            state: Some(LogState {
                logging,
                correlation,
            }),
            writes: Vec::new(),
        }
    }
}

pub(super) fn take(slot: &Mutex<Slot>) -> Option<LogState> {
    let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
    held.state.take()
}

// Every write that arrived while the dispatch held the state lands after the dispatch's own, in order.
pub(super) fn restore(slot: &Mutex<Slot>, mut state: LogState) {
    let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
    for (key, value) in held.writes.drain(..) {
        state.logging.model_call_details.insert(key, value);
    }
    held.state = Some(state);
}

pub(super) fn record(slot: &Mutex<Slot>, key: &str, value: Json) {
    let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
    let taken = held.state.take();
    let Some(mut state) = taken else {
        held.writes.push((key.to_owned(), value));
        return;
    };
    state
        .logging
        .model_call_details
        .insert(key.to_owned(), value);
    held.state = Some(state);
}

// The route reads a logged key right after the session, when a dispatch may still hold the state.
pub(super) fn detail(slot: &Mutex<Slot>, key: &str) -> Option<Json> {
    let held = slot.lock().unwrap_or_else(PoisonError::into_inner);
    let queued = held
        .writes
        .iter()
        .rev()
        .find(|(name, _value)| name.as_str() == key)
        .map(|(_name, value)| value.clone());
    queued.or_else(|| {
        held.state
            .as_ref()
            .and_then(|state| state.logging.model_call_details.get(key).cloned())
    })
}
