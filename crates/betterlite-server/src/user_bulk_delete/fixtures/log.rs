use std::sync::{Arc, Mutex, PoisonError};

// the ordered names of everything a fixture double saw or did, shared by every double of one fixture
#[derive(Clone, Default)]
pub struct EffectLog {
    entries: Arc<Mutex<Vec<String>>>,
}

impl EffectLog {
    pub fn push(&self, entry: String) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }

    #[must_use]
    pub fn events(&self) -> Vec<String> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn count_prefix(&self, prefix: &str) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|entry| entry.starts_with(prefix))
            .count()
    }
}
