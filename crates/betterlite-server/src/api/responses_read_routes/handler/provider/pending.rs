use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use scopeguard::{ScopeGuard, guard};
use tokio_util::task::TaskTracker;

use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::app::inference::chat_stream::ProxySlotRelease;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::stream_cleanup::ports::SlotRelease as _;

// the provider's answer once it came back; the route logs it when it lets go: after the response, after a refusal's failure log, or when the request is dropped
pub(super) struct Pending {
    pub(super) exit: SuccessExit,
    pub(super) logging: Arc<Mutex<LoggingState>>,
    pub(super) reply: OnceLock<FullReply>,
    // wrapper_async logs once the call answered; a post_call guardrail defers it until the post-call hook returned Ok
    pub(super) armed: bool,
    // a refusal's call details as the provider left them, put back before the log since the failure handler writes its payload and error there
    pub(super) details: Option<IndexMap<String, Json>>,
}

pub(super) type PendingLog = ScopeGuard<Pending, fn(Pending)>;

pub(super) fn pending_log(exit: SuccessExit, logging: Arc<Mutex<LoggingState>>) -> PendingLog {
    let log: fn(Pending) = log_pending;
    let pending = Pending {
        exit,
        logging,
        reply: OnceLock::new(),
        armed: false,
        details: None,
    };
    guard(pending, log)
}

fn log_pending(pending: Pending) {
    if !pending.armed {
        return;
    }
    let Some(reply) = pending.reply.into_inner() else {
        return;
    };
    if let Some(details) = pending.details {
        let mut held = pending
            .logging
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        held.model_call_details = details;
        drop(held);
    }
    pending.exit.log_full_reply(&pending.logging, reply);
}

// a read dropped before its post-call or failure hook settled the parallel limiter frees its slot, as a dropped stream does
pub(super) struct Unsettled {
    release: ProxySlotRelease,
    tracker: TaskTracker,
    key: UserAPIKeyAuth,
    pub(super) settled: bool,
}

pub(super) type SettleGuard = ScopeGuard<Unsettled, fn(Unsettled)>;

pub(super) fn settle_guard(
    state: &ResponsesReadState,
    call_id: &str,
    key: &UserAPIKeyAuth,
) -> SettleGuard {
    let shared = &state.server.shared;
    let release = ProxySlotRelease {
        logging: Arc::clone(&shared.proxy_logging),
        call_id: call_id.to_owned(),
    };
    let unsettled = Unsettled {
        release,
        tracker: shared.http.tracker.clone(),
        key: key.clone(),
        settled: false,
    };
    let free: fn(Unsettled) = free_unsettled;
    guard(unsettled, free)
}

fn free_unsettled(unsettled: Unsettled) {
    if unsettled.settled {
        return;
    }
    let Unsettled {
        release,
        tracker,
        key,
        ..
    } = unsettled;
    drop(tracker.spawn(async move {
        if let Err(error) = release.release_on_disconnect(&key).await {
            tracing::warn!(%error, "the dropped read's parallel request slot was not released");
        }
    }));
}
