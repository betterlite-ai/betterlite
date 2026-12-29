use std::sync::{Mutex, PoisonError};

use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::operation::video_edit::invalid;
use betterlite_logging::logging_state::LoggingState;

// Each attempt borrows the one pre-call log and returns it even if the future is cancelled.
pub(crate) struct AttemptLog<'call> {
    slot: &'call Mutex<Option<Box<LoggingState>>>,
    held: Option<Box<LoggingState>>,
}

impl<'call> AttemptLog<'call> {
    pub(crate) fn take(slot: &'call Mutex<Option<Box<LoggingState>>>) -> Self {
        let held = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
        Self { slot, held }
    }

    pub(crate) fn state(&mut self) -> Result<&mut LoggingState, VideoRouterError> {
        self.held
            .as_deref_mut()
            .ok_or_else(|| invalid("the video request log is in use".to_owned()))
    }
}

impl Drop for AttemptLog<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.held.take() {
            *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(state);
        }
    }
}
