use std::sync::Arc;

use axum::Router;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_server_spend::finops::cloudzero_routes::state::CloudZeroRoutesState;
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use betterlite_server_spend::finops::vantage::store::VantageLoggers;
use betterlite_server_spend::finops::vantage_exports::ExportState;
use betterlite_server_spend::finops::vantage_routes::VantageRoutesState;
use betterlite_server_spend::finops::vantage_settings::VANTAGE_CALLBACK;
use betterlite_server_spend::finops::{cloudzero_routes, vantage_exports, vantage_routes};

use crate::routes::with_request_timeout;
use crate::state::ServerState;
use crate::state::shared::shared_stores;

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
    fan_out_configured_loggers(
        &state.config.sections.callback_settings.callbacks,
        &shared.vantage_loggers,
    );
    let cipher = &state.config.general_settings.cipher;
    let http = Arc::new(shared.http.clone());
    let environment: Arc<dyn EnvironmentLookup> = Arc::new(shared.environment.clone());
    let stores = shared_stores(shared);
    let cloud = stores.clone().map_or_else(
        || CloudZeroRoutesState { backend: None },
        |database| {
            CloudZeroRoutesState::proxied(
                database,
                cipher.clone(),
                Arc::clone(&http),
                Arc::clone(&environment),
            )
        },
    );
    let settings = VantageRoutesState::database(
        stores.clone(),
        cipher.clone(),
        Arc::clone(&shared.vantage_loggers),
    );
    let endpoints = cloudzero_routes::routes(cloud)
        .merge(vantage_routes::router(settings.clone()))
        .merge(vantage_exports::routes(ExportState {
            settings,
            stores,
            http,
            environment,
        }));
    router.merge(with_request_timeout(endpoints))
}

// LiteLLM's _init_litellm_callbacks fans configured CustomLogger instances out of the
// general callback list into the success, failure and async lists at startup
fn fan_out_configured_loggers(callbacks: &[String], loggers: &VantageLoggers) {
    if !callbacks
        .iter()
        .any(|callback| callback.as_str() == VANTAGE_CALLBACK)
    {
        return;
    }
    for logger in loggers.snapshot() {
        loggers.register(Arc::clone(&logger), VantageCallbackList::Success);
        loggers.register(Arc::clone(&logger), VantageCallbackList::Failure);
        loggers.register(Arc::clone(&logger), VantageCallbackList::AsyncSuccess);
        loggers.register(logger, VantageCallbackList::AsyncFailure);
    }
}
