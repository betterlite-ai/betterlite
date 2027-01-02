use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use scopeguard::{ScopeGuard, guard};
use tokio_util::task::TaskTracker;

use crate::app::inference::chat_stream::ProxySlotRelease;
use crate::state::ServerState;
use crate::stream_cleanup::ports::SlotRelease as _;

pub(crate) struct Unsettled {
    release: ProxySlotRelease,
    tracker: TaskTracker,
    key: UserAPIKeyAuth,
    pub(crate) settled: bool,
}

pub(crate) type SettleGuard = ScopeGuard<Unsettled, fn(Unsettled)>;

pub(crate) fn settle_guard(
    server: &ServerState,
    call_id: &str,
    key: &UserAPIKeyAuth,
) -> SettleGuard {
    let shared = &server.shared;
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
            tracing::warn!(%error, "the dropped request's parallel request slot was not released");
        }
    }));
}
