use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::logging_state::LoggingState;
use betterlite_redact::secret::Redactor;
use uuid::Uuid;

use super::super::host::{self, GatewayHost};
use super::super::render;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::messages_call::MessagesCallError;

pub(in super::super) struct BridgeLogging {
    pub(in super::super) success: SuccessExit,
    pub(super) loggers: Arc<dyn LoggerResolver>,
    pub(super) redactor: Arc<Redactor>,
    pub(super) next_id: fn() -> Uuid,
}

pub(super) struct HandlerState<'request> {
    slot: &'request Mutex<LoggingState>,
    pub(super) state: LoggingState,
}

impl<'request> HandlerState<'request> {
    pub(super) fn take(
        slot: &'request Mutex<LoggingState>,
        host: &GatewayHost,
    ) -> Result<Self, MessagesCallError> {
        let state = host::logging_state(&host.anthropic.redactor, (host.clock)())
            .map_err(|error| render::plain(error.to_string()))?;
        let mut borrowed = Self { slot, state };
        borrowed.exchange();
        Ok(borrowed)
    }

    fn exchange(&mut self) {
        let mut shared = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        mem::swap(&mut *shared, &mut self.state);
        // The adapter writes call_type, stream_options and message id. xAI still posts errors to the shared details.
        mem::swap(
            &mut shared.model_call_details,
            &mut self.state.model_call_details,
        );
    }
}

impl Drop for HandlerState<'_> {
    fn drop(&mut self) {
        self.exchange();
    }
}

pub(in super::super) struct ChatLog {
    pub(in super::super) state: Arc<Mutex<LoggingState>>,
    pub(in super::super) exit: Option<SuccessExit>,
    pub(in super::super) reply: Mutex<Option<FullReply>>,
}

impl ChatLog {
    pub(super) fn finish(self) {
        let Some(exit) = self.exit else {
            return;
        };
        let Some(reply) = self
            .reply
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
        else {
            return;
        };
        let deferred = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .deferred
            .defer_async_logging;
        // Only the route's outer exit can wait for post-call guardrails.
        if !deferred {
            exit.log_full_reply(&self.state, reply);
        }
    }
}
