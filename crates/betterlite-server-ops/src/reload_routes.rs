pub mod beta;
pub mod beta_config;
pub mod beta_schedule;
pub mod beta_status;
pub mod caller;
pub mod cost_map;
pub mod cost_map_reads;
pub mod cost_map_schedule;
pub mod error;
pub mod hours;
pub mod ports;
pub mod wire;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::routing::{get, post};
use betterlite_models::source::CatalogClock;

use crate::periodic_reloads::sources::BetaHeadersSource;
use crate::periodic_reloads::state::PeriodicReloads;

use self::ports::{CatalogReload, ReloadConfigStore};

pub const COST_MAP_RELOAD_PATH: &str = "/reload/model_cost_map";
pub const COST_MAP_SCHEDULE_PATH: &str = "/schedule/model_cost_map_reload";
pub const COST_MAP_STATUS_PATH: &str = "/schedule/model_cost_map_reload/status";
pub const COST_MAP_SOURCE_PATH: &str = "/model/cost_map/source";
pub const BETA_HEADERS_RELOAD_PATH: &str = "/reload/anthropic_beta_headers";
pub const BETA_HEADERS_SCHEDULE_PATH: &str = "/schedule/anthropic_beta_headers_reload";
pub const BETA_HEADERS_STATUS_PATH: &str = "/schedule/anthropic_beta_headers_reload/status";

#[derive(Clone)]
pub struct ReloadRoutesState {
    // None is LiteLLM's prisma_client None: the cost map reload answers 500 outside its try, every other route wraps that 500
    pub config: Option<Arc<dyn ReloadConfigStore>>,
    pub catalog: Arc<dyn CatalogReload>,
    pub beta_headers: Arc<dyn BetaHeadersSource>,
    // the one B8385 state the timer checks write, so the status routes read this pod's own reload times
    pub reloads: Arc<PeriodicReloads>,
    pub clock: CatalogClock,
}

pub fn routes(state: ReloadRoutesState) -> Router {
    Router::new()
        .route(COST_MAP_RELOAD_PATH, post(cost_map::reload_model_cost_map))
        .route(
            COST_MAP_SCHEDULE_PATH,
            post(cost_map_schedule::schedule_model_cost_map_reload)
                .delete(cost_map_schedule::cancel_model_cost_map_reload),
        )
        .route(
            COST_MAP_STATUS_PATH,
            get(cost_map_reads::cost_map_reload_status),
        )
        .route(
            COST_MAP_SOURCE_PATH,
            get(cost_map_reads::model_cost_map_source),
        )
        .route(
            BETA_HEADERS_RELOAD_PATH,
            post(beta::reload_anthropic_beta_headers),
        )
        .route(
            BETA_HEADERS_SCHEDULE_PATH,
            post(beta_schedule::schedule_beta_headers_reload)
                .delete(beta_schedule::cancel_beta_headers_reload),
        )
        .route(
            BETA_HEADERS_STATUS_PATH,
            get(beta_status::anthropic_beta_headers_status),
        )
        .with_state(state)
}
