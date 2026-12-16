#![cfg(test)]

use std::sync::PoisonError;

use super::RequestStashes;

impl RequestStashes {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }
}
