use std::sync::{Arc, Mutex, PoisonError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Closed,
    Open,
    HalfOpen,
}

#[derive(Debug)]
struct State {
    phase: Phase,
    opened_at: Option<f64>,
    generation: u64,
}

// _ClassifierCircuitBreaker: one process-local timeout breaker per classifier
pub struct ClassifierCircuit {
    cooldown_seconds: f64,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    state: Mutex<State>,
}

impl ClassifierCircuit {
    #[must_use]
    pub fn new(cooldown_seconds: f64, clock: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        Self {
            cooldown_seconds,
            clock,
            state: Mutex::new(State {
                phase: Phase::Closed,
                opened_at: None,
                generation: 0,
            }),
        }
    }

    // acquire_permit: a generation-scoped permit, or None while the circuit denies the call
    #[must_use]
    pub fn acquire_permit(&self) -> Option<u64> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match state.phase {
            Phase::Closed => Some(state.generation),
            Phase::HalfOpen => None,
            Phase::Open => {
                let since = state.opened_at;
                let cooled = since.is_some_and(|opened_at| {
                    opened_at.mul_add(-1.0_f64, (self.clock)()) >= self.cooldown_seconds
                });
                if cooled {
                    state.phase = Phase::HalfOpen;
                    return Some(state.generation);
                }
                None
            }
        }
    }

    // record_success: only the current half-open recovery probe closes the circuit
    pub fn record_success(&self, permit: u64) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.phase != Phase::HalfOpen || permit != state.generation {
            return;
        }
        state.phase = Phase::Closed;
        state.opened_at = None;
    }

    // record_failure: open on a normal timeout, or reopen when the recovery probe fails
    pub fn record_failure(&self, permit: u64, is_timeout: bool) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if permit != state.generation {
            return;
        }
        match state.phase {
            Phase::Closed => {
                if !is_timeout {
                    return;
                }
            }
            Phase::HalfOpen => {}
            Phase::Open => return,
        }
        state.generation = state.generation.saturating_add(1);
        state.phase = Phase::Open;
        state.opened_at = Some((self.clock)());
    }
}

// the permit is recorded exactly once: by an explicit outcome, or by the drop that means cancellation
pub(crate) struct PermitGuard<'circuit> {
    circuit: &'circuit ClassifierCircuit,
    permit: u64,
    armed: bool,
}

impl<'circuit> PermitGuard<'circuit> {
    pub(crate) const fn new(circuit: &'circuit ClassifierCircuit, permit: u64) -> Self {
        Self {
            circuit,
            permit,
            armed: true,
        }
    }

    pub(crate) fn record_success(&mut self) {
        self.circuit.record_success(self.permit);
        self.armed = false;
    }

    pub(crate) fn record_failure(&mut self, is_timeout: bool) {
        self.circuit.record_failure(self.permit, is_timeout);
        self.armed = false;
    }
}

impl Drop for PermitGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.circuit.record_failure(self.permit, false);
        }
    }
}
