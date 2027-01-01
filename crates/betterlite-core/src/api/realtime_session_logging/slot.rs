use std::sync::{Mutex, PoisonError};

use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

pub(super) struct LogState {
    pub(super) logging: LoggingState,
    pub(super) correlation: CorrelationContext,
}

// LiteLLM's Logging object is one dict every step writes into; a dispatch owns it here while it runs.
pub(super) struct Slot {
    pub(super) state: Option<LogState>,
    // each key's newest detail write, readable while a dispatch holds the state
    pub(super) latest: IndexMap<String, Json>,
    // the writes that arrived while a dispatch held the state, applied in order when it returns
    pub(super) queued: Vec<(String, Json)>,
}

impl Slot {
    pub(super) fn apply_writes(&mut self, state: &mut LoggingState) {
        for (key, value) in self.queued.drain(..) {
            state.model_call_details.insert(key, value);
        }
    }

    pub(super) fn new(logging: LoggingState, correlation: CorrelationContext) -> Self {
        Self {
            state: Some(LogState {
                logging,
                correlation,
            }),
            latest: IndexMap::new(),
            queued: Vec::new(),
        }
    }
}

// Every write that arrived while the dispatch held the state lands after the dispatch's own, in order.
pub(super) fn restore(slot: &Mutex<Slot>, mut state: LogState) {
    let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
    held.apply_writes(&mut state.logging);
    held.state = Some(state);
}

pub(super) fn record(slot: &Mutex<Slot>, key: &str, value: Json) {
    let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
    let taken = held.state.take();
    let Some(mut state) = taken else {
        held.queued.push((key.to_owned(), value.clone()));
        held.latest.insert(key.to_owned(), value);
        return;
    };
    state
        .logging
        .model_call_details
        .insert(key.to_owned(), value.clone());
    held.latest.insert(key.to_owned(), value);
    held.state = Some(state);
}
