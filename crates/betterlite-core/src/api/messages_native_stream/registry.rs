use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
pub struct StreamRegistry {
    pumps: Arc<AtomicUsize>,
    drains: Arc<AtomicUsize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistrySizes {
    pub live_pumps: usize,
    pub detached_drains: usize,
}

// Direct calls and router attempts have separate dispatchers but compete for the same drain slots.
impl From<Arc<AtomicUsize>> for StreamRegistry {
    fn from(drains: Arc<AtomicUsize>) -> Self {
        Self {
            pumps: Arc::default(),
            drains,
        }
    }
}

impl StreamRegistry {
    pub(super) fn register_pump(&self) -> Slot {
        self.pumps.fetch_add(1, Ordering::Relaxed);
        Slot(Arc::clone(&self.pumps))
    }

    #[must_use]
    pub fn sizes(&self) -> RegistrySizes {
        RegistrySizes {
            live_pumps: self.pumps.load(Ordering::Acquire),
            detached_drains: self.drains.load(Ordering::Acquire),
        }
    }

    pub(super) fn claim_drain(&self, cap: usize) -> Option<Slot> {
        self.drains
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                active.checked_add(1).filter(|next| *next <= cap)
            })
            .ok()?;
        Some(Slot(Arc::clone(&self.drains)))
    }
}

// Each pump and each successful drain claim owns exactly one guard for its counter.
pub struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
