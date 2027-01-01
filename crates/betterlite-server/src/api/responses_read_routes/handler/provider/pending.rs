use std::sync::{Arc, Mutex};

use betterlite_logging::logging_state::LoggingState;

use crate::app::inference::success_logging::{FullReply, SuccessExit};

pub(super) struct Pending {
    pub(super) exit: SuccessExit,
    pub(super) logging: Arc<Mutex<LoggingState>>,
    pub(super) reply: Option<FullReply>,
    pub(super) armed: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.armed
            && let Some(reply) = self.reply.take()
        {
            self.exit.log_full_reply(&self.logging, reply);
        }
    }
}
