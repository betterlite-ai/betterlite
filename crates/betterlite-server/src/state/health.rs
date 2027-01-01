use std::sync::Arc;

use axum::{Extension, Router};
use betterlite_config::types::Config;
use betterlite_db::database_failures::gate::DbLookupStallTracker;
use betterlite_db::health_check_rows::HealthCheckRows;
use betterlite_env::EnvError;
use betterlite_server_management::health_cycle::ports::ProviderHealth;
use betterlite_server_management::model_deprecation::clock::SystemClock;

use crate::health_shared::error::SharedHealthSettingsError;
use crate::health_shared::results::HealthResultsCache;
use crate::health_status_routes;
use crate::health_status_routes::state::{
    DetailVisibility, HealthCheckSource, HealthCycleState, HealthStatusState, SkipDisabledModels,
    SystemRandom,
};
use crate::state::ServerState;
use crate::state::central_auth_checks::build::tracker;
use crate::state::shared::Shared;

mod connection;
mod native;
mod readiness;
mod services;
mod shared_status;
mod tests;

pub struct HealthSlot {
    pub(crate) lookup_stalls: Arc<DbLookupStallTracker>,
    pub(crate) shared_status: Result<Router, EnvError>,
    results: Arc<HealthResultsCache>,
}

impl HealthSlot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let shared_status = shared_status::router(config, shared)
            .map_err(|SharedHealthSettingsError::Environment(source)| source);
        Self {
            lookup_stalls: Arc::new(tracker()),
            shared_status,
            results: Arc::new(HealthResultsCache::default()),
        }
    }

    pub(crate) fn routes(&self, server: &Arc<ServerState>) -> Router {
        let (provider, live) = native::probes(server);
        let connection = connection::router(server, Arc::clone(&provider), live.clone());
        let status = health_status(server, provider, Arc::clone(&self.results));
        self.shared_status
            .clone()
            .unwrap_or_default()
            .merge(health_status_routes::health_status_routes(status).layer(Extension(live)))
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
    let cycle = HealthCycleState {
        provider,
        models: Arc::clone(&shared.model_cost.load().catalog),
        policy: policy.clone(),
        catalog: None,
        random: Arc::new(SystemRandom),
    };
    HealthStatusState {
        deployments: None,
        router: None,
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
