use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::auth_reconnect::probe::writer_select_one;
use betterlite_db::postgres_store::deadline::within_deadline;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::ptu::store::sleeper::Sleeper;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use tokio::time::sleep;
use tokio_util::task::TaskTracker;

use crate::health_cycle::catalog::HealthCatalog;
use crate::health_cycle::cycle::{HealthCheckRequest, HealthCycleDeps, perform_health_check};
use crate::health_cycle::endpoints::{HealthCheckResult, separate_results};
use crate::health_cycle::ports::ProbeFailure;
use crate::health_cycle::probe::ProbeOutcome;
use crate::health_probe_settings::model_info::CatalogModelInfo;
use crate::health_probe_settings::targeting::{filter_deployments_by_id, health_check_eligible};
use crate::health_readiness::shutdown_state::ShutdownState;
use crate::health_status_routes::state::HealthCycleState;
use crate::proxy_router::handle::RouterHandle;

use super::background::DeploymentSource;
use super::error::SharedHealthError;
use super::probe::{SharedHealthProbe, SharedProbeCall};

mod tests;

const NO_DATABASE_MESSAGE: &str =
    "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys";
const RANDOM_FAILED_MESSAGE: &str = "the health check random source failed";
// ShutdownState offers no notification, so the sleeper reads it as often as its own drain poll does
const SHUTDOWN_POLL: Duration = Duration::from_millis(100);

pub struct DatabaseHealthProbe {
    pub database: Option<Arc<PostgresStore>>,
    pub cycle: HealthCycleState,
    pub tasks: TaskTracker,
    pub deadline_seconds: f64,
}

impl DatabaseHealthProbe {
    pub async fn database_ready(&self) -> Result<(), ProbeFailure> {
        let Some(pool) = self.database.as_ref().and_then(|store| store.pool.as_ref()) else {
            return Err(ProbeFailure::internal(NO_DATABASE_MESSAGE.to_owned()));
        };
        let checked = within_deadline(
            "database health",
            self.deadline_seconds,
            writer_select_one(pool),
        )
        .await;
        match checked {
            Ok(result) => result.map_err(|source| ProbeFailure::internal(source.to_string())),
            Err(expired) => Err(ProbeFailure::internal(expired.to_string())),
        }
    }
}

#[async_trait]
impl SharedHealthProbe for DatabaseHealthProbe {
    async fn probe(
        &self,
        call: SharedProbeCall<'_>,
    ) -> Result<HealthCheckResult, SharedHealthError> {
        let loaded = self
            .cycle
            .catalog
            .as_ref()
            .map(|catalog| catalog.handle.load_full());
        let lookup = cycle_lookup(&self.cycle, loaded.as_ref());
        let models = CatalogModelInfo {
            catalog: self.cycle.models.as_ref(),
        };
        let Ok(mut random) = self.cycle.random.generator() else {
            return Ok(random_failure(call));
        };
        let deps = HealthCycleDeps {
            provider: self.cycle.provider.as_ref(),
            models: &models,
            policy: &self.cycle.policy,
            random: &mut random,
            tasks: &self.tasks,
        };
        let request = HealthCheckRequest {
            model_list: call.models,
            model: None,
            model_id: None,
            team_id: None,
            cli_model: None,
            details: call.details,
            max_concurrency: call.max_concurrency,
            skip_disabled: call.skip_disabled,
            lookup: lookup.as_ref(),
            instrumentation: call.instrumentation,
        };
        perform_health_check(request, deps)
            .await
            .map_err(SharedHealthError::Cycle)
    }
}

fn cycle_lookup<'state, 'loaded>(
    state: &'state HealthCycleState,
    loaded: Option<&'loaded Arc<DeploymentCatalog>>,
) -> Option<HealthCatalog<'loaded>>
where
    'state: 'loaded,
{
    let catalog = state.catalog.as_ref()?;
    Some(HealthCatalog {
        catalog: loaded?.as_ref(),
        model_group_alias: catalog.aliases.as_ref(),
        routing_groups: catalog.routing_groups.as_ref(),
        inferred_provider: catalog.inferred_provider.as_ref(),
    })
}

fn random_failure(call: SharedProbeCall<'_>) -> HealthCheckResult {
    let eligible =
        filter_deployments_by_id(&health_check_eligible(call.models, call.skip_disabled));
    let failure = ProbeFailure::internal(RANDOM_FAILED_MESSAGE.to_owned());
    let outcomes = vec![ProbeOutcome::Raised(failure); eligible.len()];
    separate_results(&eligible, &outcomes, call.details)
}

// llm_model_list as the proxy's router holds it when the cycle starts
pub struct RouterDeployments {
    pub router: Arc<RouterHandle>,
}

impl DeploymentSource for RouterDeployments {
    fn snapshot(&self) -> Option<Vec<DeploymentSpec>> {
        self.router
            .get()
            .map(|router| router.catalog_snapshot().models.clone())
    }
}

// The loop's wait between cycles: a started shutdown cuts it short and closes the loop's tracker, so the loop ends instead of starting another cycle
pub struct ShutdownSleeper {
    pub shutdown: Arc<ShutdownState>,
    pub tasks: TaskTracker,
}

impl Sleeper for ShutdownSleeper {
    fn sleep(&mut self, duration: Duration) -> impl Future<Output = ()> + Send {
        let shutdown = Arc::clone(&self.shutdown);
        let tasks = self.tasks.clone();
        async move {
            let mut remaining = duration;
            while !shutdown.is_shutting_down() {
                let step = remaining.min(SHUTDOWN_POLL);
                if step.is_zero() {
                    return;
                }
                sleep(step).await;
                remaining = remaining.saturating_sub(step);
            }
            tasks.close();
        }
    }
}
