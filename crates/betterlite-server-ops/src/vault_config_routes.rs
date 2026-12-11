use self::{
    handlers::{delete, probe, read, save},
    state::VaultState,
};
use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};

mod error;
mod handlers;
mod operations;
mod probe;
pub mod state;
pub mod store;
#[cfg(test)]
pub(crate) mod tests;

pub const PATH: &str = "/config_overrides/hashicorp_vault";
pub const PROBE_PATH: &str = "/config_overrides/hashicorp_vault/test_connection";

pub fn router(state: VaultState) -> Router {
    Router::new()
        .route(PATH, get(read).post(save).delete(delete))
        .route(PROBE_PATH, post(probe))
        .layer(DefaultBodyLimit::max(65536))
        .with_state(state)
}
