use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

// LiteLLM's _inflight_shadow_tasks and _job_starts under one lock, held only for a check and its increments
#[derive(Debug, Default)]
pub struct AdmissionState {
    pub in_flight: usize,
    pub job_starts: BTreeMap<String, i64>,
}

pub(super) fn lock(state: &Mutex<AdmissionState>) -> MutexGuard<'_, AdmissionState> {
    match state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

// LiteLLM's _release_shadow_slot: the spawned future holds this guard, so a panic runs it too
pub(super) struct SlotRelease {
    pub(super) admission: Arc<Mutex<AdmissionState>>,
}

impl Drop for SlotRelease {
    fn drop(&mut self) {
        let mut state = lock(&self.admission);
        state.in_flight = state.in_flight.saturating_sub(1);
    }
}
