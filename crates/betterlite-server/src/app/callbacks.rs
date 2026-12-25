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

use std::sync::Arc;

use axum::Router;

use self::telemetry::TelemetryInputs;
use crate::proxy_logging::hooks_service::install_hooks;
use crate::proxy_logging::startup::init_callbacks;
use crate::server::ServerError;
use crate::state::ServerState;
use crate::tracing_routes::TraceRoutesState;
use crate::tracing_routes::access::SystemClock;
use crate::tracing_routes::router::router as trace_router;

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    // the routes only read the receiver Shared holds and never start or close it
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

pub async fn start(state: &Arc<ServerState>) -> Result<(), ServerError> {
    // this module has an alerting of its own, so the server's alerting is named from the crate root
    super::super::alerting::bindings::install(state)?;
    // init_callbacks must find the alert loggers installed, so it runs after the bindings
    let configured = hooks::booted(state).await?;
    init_callbacks(&state.shared.proxy_logging, configured)?;
    // a failed runtime build already stopped startup in build_state, so Err only reaches tests that skip it
    if let Ok(runtime) = state.callback_loggers.runtime.as_ref() {
        telemetry::start(&TelemetryInputs {
            otel_v2_enabled: state.callback_loggers.otel_v2_enabled,
            catalog: &state.callback_loggers.catalog,
            runtime,
        });
    }
    install_hooks(state).await?;
    state.sdk_callbacks.install(&state.config, &state.shared)
}
