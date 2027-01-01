use std::collections::BTreeSet;
use std::sync::Arc;

use axum::Router;
use betterlite_config::sections::health_check_settings::Settings as HealthCheckSettings;
use betterlite_config::types::Config;
use betterlite_db::health_check_rows::HealthCheckRows;
use betterlite_server_management::health_cycle::ports::ProviderHealth;
use betterlite_server_management::model_deprecation::clock::SystemClock;

use crate::health_access_and_connections::visibility::HealthRouter;
use crate::health_shared::results::HealthResultsCache;
use crate::health_status_routes;
use crate::health_status_routes::state::{
    DetailVisibility, HealthCheckSource, HealthCycleState, HealthStatusState, SkipDisabledModels,
    SystemRandom,
};
use crate::state::ServerState;
use crate::state::shared::Shared;

mod connection;
mod native;
mod readiness;
mod services;
mod shared_status;
#[cfg(test)]
mod tests;

pub struct HealthSlot {
    shared_status: Router,
    settings: HealthCheckSettings,
    results: Arc<HealthResultsCache>,
    health_check_routing: bool,
    model_groups: Option<BTreeSet<String>>,
}

impl HealthSlot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let shared_status = shared_status::router(config, shared);
        Self {
            shared_status,
            settings: config.sections.health_check_settings.clone(),
            results: Arc::new(HealthResultsCache::default()),
            health_check_routing: config.sections.cooldown_state.enable_health_check_routing,
            model_groups: config.sections.health_probe_policy.model_groups.clone(),
        }
    }

    pub(crate) fn mount(&self, server: &Arc<ServerState>) -> Router {
        let entry = native::entry(server);
        let connection = connection::router(server, entry.as_ref().ok());
        let provider: Arc<dyn ProviderHealth> = Arc::new(native::Provider(entry));
        let status = health_status(server, provider, Arc::clone(&self.results));
        self.shared_status
            .clone()
            .merge(health_status_routes::health_status_routes(status))
            .merge(connection)
            .merge(services::router(server))
            .merge(readiness::routes(server))
    }

    pub(crate) fn start(&self) {
        tracing::info!(
            "background_health_check_config enabled={} shared={} interval_seconds={} max_concurrency={:?} details={} health_check_routing={} model_groups={:?}",
            self.settings.background_health_checks,
            self.settings.use_shared_health_check,
            self.settings.health_check_interval,
            self.settings.health_check_concurrency,
            self.settings.health_check_details,
            self.health_check_routing,
            self.model_groups,
        );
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
    let router = shared
        .router
        .get()
        .map(|installed| -> Arc<dyn HealthRouter> { installed });
    let deployments = router
        .as_ref()
        .and_then(|installed| installed.get_model_list(None, None).ok())
        .map(Arc::new);
    let cycle = HealthCycleState {
        provider,
        models: Arc::clone(&shared.model_cost.load().catalog),
        policy: policy.clone(),
        catalog: None,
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
