use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use axum::{Extension, Router};
use betterlite_config::types::Config;
use betterlite_db::health_check_rows::HealthCheckRows;
use betterlite_env::EnvError;
use betterlite_server_management::health_cycle::ports::ProviderHealth;
use betterlite_server_management::model_deprecation::clock::SystemClock;
use futures_util::future::{BoxFuture, Shared as SharedFuture};
use tokio::task::JoinError;
use tokio_util::task::TaskTracker;

use crate::health_shared::background::SAVE_DEADLINE;
use crate::health_shared::database_probe::{DatabaseHealthProbe, RouterDeployments};
use crate::health_shared::error::SharedHealthSettingsError;
use crate::health_shared::results::HealthResultsCache;
use crate::health_status_routes;
use crate::health_status_routes::state::{
    DetailVisibility, HealthCheckSource, HealthCycleState, HealthStatusState, LiveHealth,
    SkipDisabledModels, SystemRandom,
};
use crate::state::ServerState;
use crate::state::shared::Shared;

mod connection;
pub(crate) mod lookup;
pub(crate) mod native;
mod readiness;
mod services;
mod shared_status;
mod tests;

pub(crate) type BackgroundTask = SharedFuture<BoxFuture<'static, Result<(), Arc<JoinError>>>>;

pub struct HealthSlot {
    pub(crate) shared_status: Result<Router, EnvError>,
    pub(crate) tasks: TaskTracker,
    pub(crate) results: Arc<HealthResultsCache>,
    pub(crate) background: Mutex<Option<BackgroundTask>>,
    probes: Mutex<Option<(Arc<native::Provider>, LiveHealth)>>,
}

impl HealthSlot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        Self {
            shared_status: shared_status::router(config, shared)
                .map_err(|SharedHealthSettingsError::Environment(source)| source),
            tasks: shared.http.tracker.clone(),
            results: Arc::new(HealthResultsCache::default()),
            background: Mutex::default(),
            probes: Mutex::default(),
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

pub(crate) fn background_probe(
    server: &Arc<ServerState>,
) -> (DatabaseHealthProbe, RouterDeployments) {
    let (provider, live) = native::probes(server);
    let cycle = Arc::new(ArcSwap::from_pointee(health_cycle(server, provider)));
    let probe = DatabaseHealthProbe {
        database: server.shared.db.clone(),
        cycle: Arc::clone(&cycle),
        tasks: server.health.tasks.clone(),
        deadline_seconds: SAVE_DEADLINE.as_secs_f64(),
    };
    let deployments = RouterDeployments { live, cycle };
    (probe, deployments)
}

fn health_status(
    server: &ServerState,
    provider: Arc<dyn ProviderHealth>,
    results: Arc<HealthResultsCache>,
) -> HealthStatusState {
    let shared = &server.shared;
    let settings = &server.config.sections.health_check_settings;
    let cycle = health_cycle(server, provider);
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
        skip_disabled_models: if cycle.policy.skip_disabled_models {
            SkipDisabledModels::Skip
        } else {
            SkipDisabledModels::Keep
        },
        results,
        rows: health_rows(server),
        clock: Arc::new(SystemClock),
        tasks: shared.http.tracker.clone(),
        cycle,
    }
}

fn health_cycle(server: &ServerState, provider: Arc<dyn ProviderHealth>) -> HealthCycleState {
    let snapshot = server.shared.model_cost.load();
    HealthCycleState {
        provider,
        models: Arc::clone(&snapshot.catalog),
        policy: server.config.sections.health_probe_policy.clone(),
        catalog: None,
        random: Arc::new(SystemRandom),
    }
}

pub(crate) fn health_rows(server: &ServerState) -> Option<Arc<HealthCheckRows>> {
    let store = server.shared.db.as_deref()?.clone();
    let next_id = server.executor.next_id;
    Some(Arc::new(HealthCheckRows {
        store,
        new_id: Arc::new(move || next_id().to_string()),
    }))
}
