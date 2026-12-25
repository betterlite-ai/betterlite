use std::sync::Arc;

use axum::Router;
use axum::routing::{delete, get, post};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_secrets::secret_codec::CipherSettings;

use self::store::DatabaseVantageSettings;
use self::store::VantageSettingsStore;
use crate::finops::vantage::store::VantageLoggers;

mod auth;
pub mod body;
mod error;
mod handlers;
pub mod store;

#[path = "vantage_routes/tests/auth_guard.rs"]
mod auth_guard;
#[path = "vantage_routes/tests/body_corpus.rs"]
mod body_corpus;
#[path = "vantage_routes/tests/database.rs"]
mod database;
#[path = "vantage_routes/tests/decrypt_failure.rs"]
mod decrypt_failure;
#[path = "vantage_routes/tests/delete_settings.rs"]
mod delete_settings;
#[path = "vantage_routes/tests/get_settings.rs"]
mod get_settings;
#[path = "vantage_routes/tests/init_settings.rs"]
mod init_settings;
#[path = "vantage_routes/tests/mask_view.rs"]
mod mask_view;
#[path = "vantage_routes/tests/support.rs"]
mod support;
#[path = "vantage_routes/tests/update_no_fields.rs"]
mod update_no_fields;
#[path = "vantage_routes/tests/update_settings.rs"]
mod update_settings;
#[path = "vantage_routes/tests/validation_body.rs"]
mod validation_body;

pub const SETTINGS_PATH: &str = "/vantage/settings";
pub const INIT_PATH: &str = "/vantage/init";
pub const DELETE_PATH: &str = "/vantage/delete";

// The live route inputs: the settings store, absent when no database is connected, and B3067's callback lists.
#[derive(Clone)]
pub struct VantageRoutesState {
    pub store: Option<Arc<dyn VantageSettingsStore>>,
    pub loggers: Arc<VantageLoggers>,
}

impl VantageRoutesState {
    // The composition root's form: the shared database, its replica flags and the resolved cipher.
    #[must_use]
    pub fn database(
        database: Option<Arc<PostgresStore>>,
        availability: Availability,
        cipher: CipherSettings,
        loggers: Arc<VantageLoggers>,
    ) -> Self {
        let store = database.map(|store| -> Arc<dyn VantageSettingsStore> {
            Arc::new(DatabaseVantageSettings::new(store, availability, cipher))
        });
        Self { store, loggers }
    }
}

pub fn router(state: VantageRoutesState) -> Router {
    Router::new()
        .route(
            SETTINGS_PATH,
            get(handlers::get_settings).put(handlers::update_settings),
        )
        .route(INIT_PATH, post(handlers::init_settings))
        .route(DELETE_PATH, delete(handlers::delete_settings))
        .with_state(state)
}
