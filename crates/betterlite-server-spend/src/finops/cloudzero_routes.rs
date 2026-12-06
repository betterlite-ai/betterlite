use axum::Router;
use axum::routing::{delete, get, post};

use self::state::CloudZeroRoutesState;

mod auth;
pub mod backend;
pub mod body;
mod database;
mod delete_settings;
mod dry_run_export;
pub mod error;
mod export_settings;
mod get_settings;
mod init_settings;
mod response;
pub mod state;
pub mod transport;
mod update_settings;

// The six routes answer 401 without an authenticated AuthContext; the role checks live in the handlers.
pub fn routes(state: CloudZeroRoutesState) -> Router {
    Router::new()
        .route(
            "/cloudzero/settings",
            get(get_settings::get_settings).put(update_settings::update_settings),
        )
        .route("/cloudzero/init", post(init_settings::init_settings))
        .route("/cloudzero/dry-run", post(dry_run_export::dry_run_export))
        .route("/cloudzero/export", post(export_settings::export_settings))
        .route(
            "/cloudzero/delete",
            delete(delete_settings::delete_settings),
        )
        .with_state(state)
}

#[path = "cloudzero_routes/tests/auth_tests.rs"]
mod auth_tests;
#[path = "cloudzero_routes/tests/corpus_tests.rs"]
mod corpus_tests;
#[path = "cloudzero_routes/tests/database_backend_tests.rs"]
mod database_backend_tests;
#[path = "cloudzero_routes/tests/database_tests.rs"]
mod database_tests;
#[path = "cloudzero_routes/tests/decrypt_tests.rs"]
mod decrypt_tests;
#[path = "cloudzero_routes/tests/delete_settings_tests.rs"]
mod delete_settings_tests;
#[path = "cloudzero_routes/tests/dry_run_export_tests.rs"]
mod dry_run_export_tests;
#[path = "cloudzero_routes/tests/export_tests.rs"]
mod export_tests;
#[path = "cloudzero_routes/tests/get_settings_tests.rs"]
mod get_settings_tests;
#[path = "cloudzero_routes/tests/init_settings_tests.rs"]
mod init_settings_tests;
#[path = "cloudzero_routes/tests/malformed_tests.rs"]
mod malformed_tests;
#[path = "cloudzero_routes/tests/mask_tests.rs"]
mod mask_tests;
#[path = "cloudzero_routes/tests/missing_settings_tests.rs"]
mod missing_settings_tests;
#[path = "cloudzero_routes/tests/support.rs"]
mod support;
#[path = "cloudzero_routes/tests/transport_tests.rs"]
mod transport_tests;
#[path = "cloudzero_routes/tests/update_no_fields_tests.rs"]
mod update_no_fields_tests;
#[path = "cloudzero_routes/tests/update_settings_tests.rs"]
mod update_settings_tests;
