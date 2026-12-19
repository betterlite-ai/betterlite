use std::sync::Arc;

use axum::Router;
use betterlite_config::sections::health_check_settings::Settings as HealthCheckSettings;
use betterlite_config::types::Config;
use betterlite_models::catalog::ModelCatalog;
use betterlite_server_management::health_cycle::ports::{
    ProbeFailure, ProbeRequest, ProbeResponse, ProviderHealth,
};
use betterlite_server_management::model_deprecation::clock::SystemClock;
use tokio_util::task::TaskTracker;

use crate::health_access_and_connections::visibility::HealthRouter as _;
use crate::health_shared::results::HealthResultsCache;
use crate::health_status_routes;
use crate::health_status_routes::state::{
    DetailVisibility, HealthCheckSource, HealthCycleState, HealthResultsSource, HealthStatusState,
    SkipDisabledModels, SystemRandom,
};
use crate::state::shared::Shared;

mod connection;
mod readiness;
mod services;
mod shared_status;
#[cfg(test)]
mod tests;

pub struct HealthSlot {
    routes: Router,
    settings: HealthCheckSettings,
    results: Arc<HealthResultsCache>,
}

impl HealthSlot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let results = Arc::new(HealthResultsCache::default());
        let result_source: Arc<dyn HealthResultsSource> =
            Arc::<HealthResultsCache>::clone(&results);
        let models = Arc::<ModelCatalog>::clone(&shared.bundled_catalog);
        let router = shared.router.get();
        let deployments = router
            .as_ref()
            .and_then(|router| router.get_model_list(None, None).ok())
            .map(Arc::new);
        let health_router = router.map(|router| {
            let router: Arc<dyn crate::health_access_and_connections::visibility::HealthRouter> =
                router;
            router
        });
        let connection_test = connection::router(config, &shared, health_router.clone());
        let shared_status = shared_status::router(config);
        let services = services::router(config, shared);
        let status = HealthStatusState {
            deployments,
            router: health_router,
            user_model: None,
            health_check_details: if config.sections.health_check_settings.health_check_details {
                DetailVisibility::Shown
            } else {
                DetailVisibility::Hidden
            },
            health_check_concurrency: config
                .sections
                .health_check_settings
                .health_check_concurrency
                .and_then(|value| usize::try_from(value).ok()),
            use_background_health_checks: if config
                .sections
                .health_check_settings
                .background_health_checks
            {
                HealthCheckSource::Background
            } else {
                HealthCheckSource::Live
            },
            skip_disabled_models: if config.sections.health_probe_policy.skip_disabled_models {
                SkipDisabledModels::Skip
            } else {
                SkipDisabledModels::Keep
            },
            results: result_source,
            rows: shared.db.as_ref().map(|store| {
                Arc::new(betterlite_db::health_check_rows::HealthCheckRows {
                    store: store.as_ref().clone(),
                    new_id: Arc::new(|| uuid::Uuid::new_v4().to_string()),
                })
            }),
            clock: Arc::new(SystemClock),
            tasks: TaskTracker::new(),
            cycle: HealthCycleState {
                provider: Arc::new(UnavailableProvider),
                models,
                policy: config.sections.health_probe_policy.clone(),
                catalog: None,
                random: Arc::new(SystemRandom),
            },
        };
        let readiness = readiness::routes(config, shared);
        Self {
            routes: health_status_routes::health_status_routes(status)
                .merge(readiness)
                .merge(connection_test)
                .merge(shared_status)
                .merge(services),
            settings: config.sections.health_check_settings.clone(),
            results,
        }
    }

    pub(crate) fn mount(&self) -> Router {
        self.routes.clone()
    }

    pub(crate) fn start(&self) {
        let _cache = Arc::clone(&self.results);
        tracing::info!(
            "background_health_check_config enabled={} shared={} interval_seconds={} max_concurrency={:?} details={} health_check_routing=false model_groups=None",
            self.settings.background_health_checks,
            self.settings.use_shared_health_check,
            self.settings.health_check_interval,
            self.settings.health_check_concurrency,
            self.settings.health_check_details,
        );
    }
}

struct UnavailableProvider;

#[async_trait::async_trait]
impl ProviderHealth for UnavailableProvider {
    async fn check(&self, _request: ProbeRequest) -> Result<ProbeResponse, ProbeFailure> {
        Err(ProbeFailure::internal(
            "health check provider adapter is unavailable".to_owned(),
        ))
    }
}
