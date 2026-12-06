use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;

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

    // a process-wide monotonic clock in seconds, the default the pinned breaker reads
    #[must_use]
    pub fn monotonic_clock() -> Arc<dyn Fn() -> f64 + Send + Sync> {
        Arc::new(monotonic_now)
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
                let cooled = since
                    .is_some_and(|opened_at| (self.clock)() - opened_at >= self.cooldown_seconds);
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

fn monotonic_now() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}
