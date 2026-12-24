pub mod alerting;
pub mod audit_startup;
pub mod azure_content_safety;
pub mod catalog;
pub mod hooks;
pub mod post_call;
pub mod prometheus_hook;
pub mod prompt_injection;
pub mod telemetry;
pub mod tenant_destinations;
pub mod third_party_legacy;

use std::future::{Ready, ready};
use std::sync::Arc;

use axum::Router;

use crate::proxy_logging::startup::init_callbacks;
use crate::server::ServerError;
use crate::state::ServerState;
use crate::tracing_routes::TraceRoutesState;
use crate::tracing_routes::access::SystemClock;
use crate::tracing_routes::router::router as trace_router;

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    // the lifespan starts and closes the receiver, so the routes only read the one it handed to Shared
    let traces = trace_router(TraceRoutesState {
        receiver: state.shared.trace_receiver.clone(),
        master_key: state.config.general_settings.master_key.clone(),
        clock: Arc::new(SystemClock),
    });
    router.merge(traces)
}

#[cfg_attr(test, mutants::skip)]
pub fn mount_public(router: Router, _state: &Arc<ServerState>) -> Router {
    // the area owner adds its public routes
    router.merge(Router::new())
}

// install awaits nothing and an async fn without an await fails clippy::unused_async, so start returns a ready future
pub fn start(state: &Arc<ServerState>) -> Ready<Result<(), ServerError>> {
    // this module has an alerting of its own, so the server's alerting is named from the crate root
    let started = super::super::alerting::bindings::install(state)
        .map_err(ServerError::from)
        // init_callbacks must find the alert loggers installed, so it runs after the bindings
        .and_then(|()| {
            let configured = hooks::configured(state)?;
            init_callbacks(&state.shared.proxy_logging, configured)?;
            state.sdk_callbacks.install(&state.config, &state.shared)
        });
    ready(started)
}
