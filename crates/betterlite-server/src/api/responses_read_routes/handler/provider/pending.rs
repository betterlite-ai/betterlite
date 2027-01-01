use std::sync::{Arc, Mutex, OnceLock};

use betterlite_logging::logging_state::LoggingState;
use scopeguard::{ScopeGuard, guard};

use crate::app::inference::success_logging::{FullReply, SuccessExit};

// the provider's answer once it came back; the route logs it when it lets go: after the response, after a refusal's failure log, or when the request is dropped
pub(super) struct Pending {
    pub(super) exit: SuccessExit,
    pub(super) logging: Arc<Mutex<LoggingState>>,
    pub(super) reply: OnceLock<FullReply>,
    // wrapper_async logs once the call answered; a post_call guardrail defers it until the post-call hook returned Ok
    pub(super) armed: bool,
}

pub(super) type PendingLog = ScopeGuard<Pending, fn(Pending)>;

pub(super) fn pending_log(exit: SuccessExit, logging: Arc<Mutex<LoggingState>>) -> PendingLog {
    let log: fn(Pending) = log_pending;
    let pending = Pending {
        exit,
        logging,
        reply: OnceLock::new(),
        armed: false,
    };
    guard(pending, log)
}

fn log_pending(pending: Pending) {
    if pending.armed
        && let Some(reply) = pending.reply.into_inner()
    {
        pending.exit.log_full_reply(&pending.logging, reply);
    }
}
