use std::sync::Weak;

use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use chrono::Utc;

use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::state::ServerState;

// function_setup opens a Logging object for an attempt no caller handed one, so the selector hooks still see its outcome
pub(super) struct OwnAttempt {
    logging: OwnCallLogging,
    pub(super) handle: LoggingHandle,
}

impl OwnAttempt {
    // a server that is gone, or whose logging wiring never started, leaves the attempt unlogged as before startup
    pub(super) fn open(server: &Weak<ServerState>, request: &RequestMap) -> Option<Self> {
        let state = server.upgrade()?;
        let logging = match OwnCallLogging::for_server(&state) {
            Ok(logging) => logging,
            Err(error) => {
                tracing::warn!(%error, "a routed attempt without a logging object logs nothing");
                return None;
            }
        };
        match logging.start(request) {
            Ok(handle) => Some(Self { logging, handle }),
            Err(error) => {
                tracing::warn!(%error, "a routed attempt without a logging object logs nothing");
                None
            }
        }
    }

    // the attempt's failure is logged through the handle's stamp, and a stream is logged by whoever reads it
    pub(super) fn served(&self, outcome: &Result<CallOutcome, CallError>) {
        let Ok(CallOutcome::Response(body)) = outcome else {
            return;
        };
        let answered_at = Utc::now().fixed_offset();
        self.logging
            .served(&self.handle, SuccessResult::Chat(body.clone()), answered_at);
    }
}
