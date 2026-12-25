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

use crate::proxy_logging::hooks_service::install_hooks;
use crate::proxy_logging::startup::init_callbacks;
use crate::server::ServerError;
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub fn mount(router: Router, _state: &Arc<ServerState>) -> Router {
    // the area owner adds its keyed routes
    router.merge(Router::new())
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
    let configured = hooks::configured(&state.config, &mut |name, args| {
        hooks::hook_for(name, args, state)
    })?;
    init_callbacks(&state.shared.proxy_logging, configured)?;
    install_hooks(state).await?;
    state.sdk_callbacks.install(&state.config, &state.shared)
}
