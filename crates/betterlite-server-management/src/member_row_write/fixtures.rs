use std::sync::{Mutex, MutexGuard, PoisonError};

pub mod budgets;
pub mod fakes;
pub mod rows;

// a poisoned fixture mutex still hands out its guard, since the fakes must keep reporting their calls
pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => PoisonError::into_inner(poisoned),
    }
}
