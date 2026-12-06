use axum::Router;
use axum::routing::{delete, get, post};

use self::state::CloudZeroRoutesState;

mod auth;
pub mod backend;
mod body;
mod database;
pub mod error;
mod handlers;
mod response;
pub mod state;
mod transport;

// The six routes answer 401 without an authenticated AuthContext; the role checks live in the handlers.
pub fn routes(state: CloudZeroRoutesState) -> Router {
    Router::new()
        .route(
            "/cloudzero/settings",
            get(handlers::get_settings).put(handlers::update_settings),
        )
        .route("/cloudzero/init", post(handlers::init_settings))
        .route("/cloudzero/dry-run", post(handlers::dry_run_export))
        .route("/cloudzero/export", post(handlers::export_settings))
        .route("/cloudzero/delete", delete(handlers::delete_settings))
        .with_state(state)
}

#[cfg(test)]
#[path = "cloudzero_routes/tests/support.rs"]
mod support;

#[cfg(test)]
#[path = "cloudzero_routes/tests/get_settings_tests.rs"]
mod get_settings_tests;

#[cfg(test)]
#[path = "cloudzero_routes/tests/missing_settings_tests.rs"]
mod missing_settings_tests;

#[cfg(test)]
#[path = "cloudzero_routes/tests/update_no_fields_tests.rs"]
mod update_no_fields_tests;

#[cfg(test)]
#[path = "cloudzero_routes/tests/update_settings_tests.rs"]
mod update_settings_tests;

#[cfg(test)]
#[path = "cloudzero_routes/tests/init_settings_tests.rs"]
mod init_settings_tests;

#[cfg(test)]
#[path = "cloudzero_routes/tests/dry_run_export_tests.rs"]
mod dry_run_export_tests;

#[cfg(test)]
#[path = "cloudzero_routes/tests/export_tests.rs"]
mod export_tests;

#[cfg(test)]
#[path = "cloudzero_routes/tests/delete_settings_tests.rs"]
mod delete_settings_tests;

#[cfg(test)]
#[path = "cloudzero_routes/tests/auth_tests.rs"]
mod auth_tests;

#[cfg(test)]
#[path = "cloudzero_routes/tests/malformed_tests.rs"]
mod malformed_tests;

#[cfg(test)]
#[path = "cloudzero_routes/tests/decrypt_tests.rs"]
mod decrypt_tests;

#[cfg(test)]
#[path = "cloudzero_routes/tests/mask_tests.rs"]
mod mask_tests;
