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

// install awaits nothing and an async fn without an await fails clippy::unused_async, so start returns a ready future
pub fn start(state: &Arc<ServerState>) -> Ready<Result<(), ServerError>> {
    // this module has an alerting of its own, so the server's alerting is named from the crate root
    ready(super::super::alerting::bindings::install(state).map_err(ServerError::from))
}
