use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

// every fake appends here, so a test can assert read and write order across them
pub(crate) type EventLog = Arc<Mutex<Vec<String>>>;

// a poisoned lock still guards the log; the panic belongs to the test that poisoned it
pub(crate) trait EventLogAccess {
    fn locked(&self) -> MutexGuard<'_, Vec<String>>;
    fn record(&self, event: String);
    #[must_use]
    fn events(&self) -> Vec<String>;
}

impl EventLogAccess for EventLog {
    fn locked(&self) -> MutexGuard<'_, Vec<String>> {
        self.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record(&self, event: String) {
        self.locked().push(event);
    }

    fn events(&self) -> Vec<String> {
        self.locked().clone()
    }
}
