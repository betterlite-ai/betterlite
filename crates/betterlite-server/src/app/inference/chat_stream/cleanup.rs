use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use super::ProxySlotRelease;
use crate::state::ServerState;
use crate::stream_cleanup::cleanup::DisconnectCleanup;
use crate::stream_cleanup::ports::RequestLogging;

// B8605's cleanup for one streamed request on the server's tracker; the v3 limiter finds its slot by the call id
pub(crate) fn disconnect_cleanup(
    server: &ServerState,
    logging: Arc<dyn RequestLogging>,
    call_id: String,
) -> DisconnectCleanup<UserAPIKeyAuth> {
    DisconnectCleanup {
        logging,
        slots: Arc::new(ProxySlotRelease {
            logging: Arc::clone(&server.shared.proxy_logging),
            call_id,
        }),
        tracker: server.shared.http.tracker.clone(),
        disable_streaming_logging: server.config.sections.streaming_logging.disable,
    }
}
