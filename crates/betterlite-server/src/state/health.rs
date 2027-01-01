use std::sync::Arc;

use axum::Router;
use betterlite_config::types::Config;
use betterlite_db::health_check_rows::HealthCheckRows;
use betterlite_env::EnvError;
use betterlite_router::catalog_updates::catalog::CatalogHandle;
use betterlite_server_management::health_cycle::ports::ProviderHealth;
use betterlite_server_management::model_deprecation::clock::SystemClock;

use crate::health_access_and_connections::visibility::HealthRouter;
use crate::health_shared::results::HealthResultsCache;
use crate::health_status_routes;
use crate::health_status_routes::state::{
    CycleCatalog, DetailVisibility, HealthCheckSource, HealthCycleState, HealthStatusState,
    SkipDisabledModels, SystemRandom,
};
use crate::state::ServerState;
use crate::state::shared::Shared;

mod connection;
mod native;
mod readiness;
mod services;
mod shared_status;
mod tests;

pub struct HealthSlot {
    pub(crate) shared_status: Result<Router, EnvError>,
    results: Arc<HealthResultsCache>,
}

impl HealthSlot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        Self {
            shared_status: shared_status::router(config, shared),
            results: Arc::new(HealthResultsCache::default()),
        }
    }

    pub(crate) fn routes(&self, server: &Arc<ServerState>) -> Router {
        let entry = native::entry(server);
        let connection = connection::router(server, entry.as_ref().ok());
        let provider: Arc<dyn ProviderHealth> = Arc::new(native::Provider(entry));
        let status = health_status(server, provider, Arc::clone(&self.results));
        self.shared_status
            .clone()
            .unwrap_or_default()
            .merge(health_status_routes::health_status_routes(status))
            .merge(connection)
            .merge(services::router(server))
            .merge(readiness::routes(server))
    }
}

fn health_status(
    server: &ServerState,
    provider: Arc<dyn ProviderHealth>,
    results: Arc<HealthResultsCache>,
) -> HealthStatusState {
    let shared = &server.shared;
    let settings = &server.config.sections.health_check_settings;
    let policy = &server.config.sections.health_probe_policy;
    let installed = shared.router.get();
    let (deployments, catalog) = installed.as_ref().map_or((None, None), |live| {
        let snapshot = live.catalog_snapshot();
        let indexes = live.indexes_snapshot();
        let rows = Arc::new(snapshot.models.clone());
        let inference = Arc::clone(live);
        let cycle_catalog = CycleCatalog {
            handle: Arc::new(CatalogHandle::new(snapshot)),
            aliases: Arc::new(indexes.aliases.clone()),
            routing_groups: Arc::new(indexes.routing_groups.clone()),
            inferred_provider: Arc::new(move |model: &str| (inference.inferred)(model)),
        };
        (Some(rows), Some(cycle_catalog))
    });
    let router = installed.map(|live| -> Arc<dyn HealthRouter> { live });
    let cycle = HealthCycleState {
        provider,
        models: Arc::clone(&shared.model_cost.load().catalog),
        policy: policy.clone(),
        catalog,
        random: Arc::new(SystemRandom),
    };
    HealthStatusState {
        deployments,
        router,
        user_model: shared.cli.user_model.clone(),
        health_check_details: if settings.health_check_details {
            DetailVisibility::Shown
        } else {
            DetailVisibility::Hidden
        },
        health_check_concurrency: settings
            .health_check_concurrency
            .and_then(|value| usize::try_from(value).ok()),
        use_background_health_checks: if settings.background_health_checks {
            HealthCheckSource::Background
        } else {
            HealthCheckSource::Live
        },
        skip_disabled_models: if policy.skip_disabled_models {
            SkipDisabledModels::Skip
        } else {
            SkipDisabledModels::Keep
        },
        results,
        rows: shared.db.as_ref().map(|store| {
            Arc::new(HealthCheckRows {
                store: store.as_ref().clone(),
                new_id: Arc::new(|| uuid::Uuid::new_v4().to_string()),
            })
        }),
        clock: Arc::new(SystemClock),
        tasks: shared.http.tracker.clone(),
        cycle,
    }
}
