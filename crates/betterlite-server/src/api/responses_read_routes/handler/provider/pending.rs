use std::sync::{Arc, Mutex, OnceLock};

use betterlite_logging::logging_state::LoggingState;
use scopeguard::{ScopeGuard, guard};
use tokio_util::task::TaskTracker;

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

// wrapper_async logged the answer before the hook raised, so a refusal waits for that log before the failure handler writes the state
pub(super) async fn log_before_failure(pending: &mut Pending) {
    if !pending.armed {
        return;
    }
    let Some(reply) = pending.reply.take() else {
        return;
    };
    let own = TaskTracker::new();
    let first = SuccessExit {
        handler: Arc::clone(&pending.exit.handler),
        tracker: own.clone(),
        proxy_logging: Arc::clone(&pending.exit.proxy_logging),
    };
    first.log_full_reply(&pending.logging, reply);
    // the server's tracker still holds the log on shutdown when the client goes away meanwhile
    let settled = pending.exit.tracker.spawn(async move {
        own.close();
        own.wait().await;
    });
    if let Err(error) = settled.await {
        tracing::error!(%error, "the success log before the failure answer stopped");
    }
}
