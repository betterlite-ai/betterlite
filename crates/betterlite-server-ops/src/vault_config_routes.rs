use self::{
    handlers::{Action, handle},
    state::VaultState,
};
use axum::{
    Router,
    extract::{DefaultBodyLimit, Extension},
    routing::{MethodFilter, on},
};

mod error;
mod handlers;
mod operations;
mod probe;
pub mod state;
pub mod store;
pub(crate) mod tests;

pub const PATH: &str = "/config_overrides/hashicorp_vault";
pub const PROBE_PATH: &str = "/config_overrides/hashicorp_vault/test_connection";

pub fn router(state: VaultState) -> Router {
    let mut routes = Router::new();
    for (path, method, action) in [
        (PATH, MethodFilter::GET, Action::Read),
        (PATH, MethodFilter::POST, Action::Save),
        (PATH, MethodFilter::DELETE, Action::Delete),
        (PROBE_PATH, MethodFilter::POST, Action::Probe),
    ] {
        routes = routes.route(path, on(method, handle).layer(Extension(action)));
    }
    routes
        .layer(DefaultBodyLimit::max(0x0001_0000))
        .with_state(state)
}
