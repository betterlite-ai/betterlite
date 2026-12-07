#![expect(
    clippy::pub_use,
    reason = "B836 keeps the server path the oracle helper imports"
)]

pub mod encryption;
pub mod error;
pub mod lookup;
pub mod masking;
pub mod merge;
pub mod registry;
pub mod request;
pub mod state;
pub use betterlite_server_management::credential_store as store;

mod context;
mod create;
mod delete;
mod patch;
mod read;
mod wire;

pub mod migration;
pub mod rotation;

use axum::Router;
use axum::routing::{get, patch};

pub fn router(state: state::CredentialState) -> Router {
    Router::new()
        .route(
            "/credentials",
            get(read::list_credentials).post(create::create_credential),
        )
        .route(
            "/credentials/by_name/{*credential_name}",
            get(read::get_credential_by_name),
        )
        .route(
            "/credentials/by_model/{model_id}",
            get(read::get_credential_by_model),
        )
        .route(
            "/credentials/{*credential_name}",
            patch(patch::update_credential).delete(delete::delete_credential),
        )
        .with_state(state)
}

mod tests;
