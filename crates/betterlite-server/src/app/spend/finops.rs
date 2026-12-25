use std::sync::Arc;

use axum::Router;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_db::database_replica::availability::Availability;
use betterlite_server_spend::finops::cloudzero_routes::state::CloudZeroRoutesState;
use betterlite_server_spend::finops::vantage_exports::ExportState;
use betterlite_server_spend::finops::vantage_routes::VantageRoutesState;
use betterlite_server_spend::finops::{cloudzero_routes, vantage_exports, vantage_routes};

use crate::routes::with_request_timeout;
use crate::state::ServerState;

mod tests;

pub(crate) const PATHS: [&str; 10] = [
    "/cloudzero/settings",
    "/cloudzero/init",
    "/cloudzero/dry-run",
    "/cloudzero/export",
    "/cloudzero/delete",
    vantage_routes::SETTINGS_PATH,
    vantage_routes::INIT_PATH,
    vantage_exports::PREVIEW_PATH,
    vantage_exports::EXPORT_PATH,
    vantage_routes::DELETE_PATH,
];

pub(crate) fn mount(router: Router, state: &ServerState) -> Router {
    let shared = &state.shared;
    let cipher = &state.config.general_settings.cipher;
    let http = Arc::new(shared.http.clone());
    let environment: Arc<dyn EnvironmentLookup> = Arc::new(shared.environment.clone());
    let cloud = shared.db.as_ref().map_or_else(
        || CloudZeroRoutesState { backend: None },
        |database| {
            CloudZeroRoutesState::proxied(
                Arc::clone(database),
                Availability::default(),
                cipher.clone(),
                Arc::clone(&http),
                Arc::clone(&environment),
            )
        },
    );
    let settings = VantageRoutesState::database(
        shared.db.clone(),
        Availability::default(),
        cipher.clone(),
        Arc::clone(&shared.vantage_loggers),
    );
    let endpoints = cloudzero_routes::routes(cloud)
        .merge(vantage_routes::router(settings.clone()))
        .merge(vantage_exports::routes(ExportState {
            settings,
            database: shared.db.clone(),
            http,
            environment,
        }));
    router.merge(with_request_timeout(endpoints))
}
