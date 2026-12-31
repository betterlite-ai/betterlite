use std::sync::Arc;

use axum::Router;
use betterlite_config::env_integer::timeout::RequestTimeout;

use crate::api::realtime_routes::{PassThroughHooks, RealtimeCallsServices, router};
use crate::app::inference::router_calls::realtime_executors::WebRtcTransport;
use crate::auth::body_buffering::max_body_bytes;
use crate::state::ServerState;

mod production;
mod tests;
mod transport;

use self::production::{Enrich, Routing, unix_now};
use self::transport::Transport;

// proxy_server.py's three POST aliases, wired once to the server's state.
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let routing = Arc::new(Routing {
        state: Arc::clone(state),
    });
    let services = RealtimeCallsServices {
        signing_key: state.config.general_settings.cipher.signing_key.clone(),
        now: unix_now,
        body_limit: max_body_bytes,
        enrich: Arc::new(Enrich {
            state: Arc::clone(state),
        }),
        hooks: Arc::new(PassThroughHooks),
        routing: Arc::<Routing>::clone(&routing),
        dispatch: routing,
    };
    router(Arc::new(services))
}

impl ServerState {
    fn realtime_timeout(&self) -> f64 {
        self.config
            .litellm_settings
            .request_timeout
            .unwrap_or(RequestTimeout::DEFAULT_SECONDS)
    }

    pub(crate) fn realtime_transport(self: &Arc<Self>) -> (Arc<dyn WebRtcTransport>, f64) {
        let timeout = self.realtime_timeout();
        let transport = Transport::build(self, timeout);
        (Arc::new(transport), timeout)
    }
}
