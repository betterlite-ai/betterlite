use std::sync::{Arc, Mutex};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_state::LoggingState;
use scopeguard::{ScopeGuard, guard};
use tokio_util::task::TaskTracker;

use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::app::inference::chat_stream::ProxySlotRelease;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::stream_cleanup::ports::SlotRelease as _;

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
    let unsettled = Unsettled {
        release: ProxySlotRelease {
            logging: Arc::clone(&shared.proxy_logging),
            call_id: call_id.to_owned(),
        },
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
    drop(unsettled.tracker.spawn(async move {
        let released = unsettled.release.release_on_disconnect(&unsettled.key);
        if let Err(error) = released.await {
            tracing::warn!(%error, "the dropped read's parallel request slot was not released");
        }
    }));
}
