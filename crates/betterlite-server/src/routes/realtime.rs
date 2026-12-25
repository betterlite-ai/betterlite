use std::sync::Arc;

use axum::Router;
use betterlite_config::env_integer::timeout::RequestTimeout;

use crate::api::realtime_routes::{PassThroughHooks, RealtimeCallsServices, router};
use crate::auth::body_buffering::max_body_bytes;
use crate::state::ServerState;

pub(super) mod production;
pub(super) mod transport;

use self::production::{Enrich, Routing, unix_now};
use self::transport::Transport;

// proxy_server.py's three POST aliases, wired once to the server's state.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let request_timeout_seconds = state
        .config
        .litellm_settings
        .request_timeout
        .unwrap_or(RequestTimeout::DEFAULT_SECONDS);
    let services = RealtimeCallsServices {
        signing_key: state.config.general_settings.cipher.signing_key.clone(),
        now: unix_now,
        body_limit: max_body_bytes,
        enrich: Arc::new(Enrich {
            state: Arc::clone(state),
        }),
        hooks: Arc::new(PassThroughHooks),
        routing: Arc::new(Routing {
            executor: Arc::clone(&state.executor),
        }),
        dispatch: Arc::new(Transport::build(state, request_timeout_seconds)),
    };
    router(Arc::new(services))
}
