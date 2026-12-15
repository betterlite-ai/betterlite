use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::auth_reconnect::probe::writer_select_one;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_server::health_shared::error::SharedHealthError;
use betterlite_server::health_shared::probe::{SharedHealthProbe, SharedProbeCall};
use betterlite_server::health_status_routes::state::HealthCycleState;
use betterlite_server_management::health_cycle::catalog::HealthCatalog;
use betterlite_server_management::health_cycle::cycle::{
    HealthCheckRequest, HealthCycleDeps, perform_health_check,
};
use betterlite_server_management::health_cycle::endpoints::{HealthCheckResult, separate_results};
use betterlite_server_management::health_cycle::ports::ProbeFailure;
use betterlite_server_management::health_cycle::probe::ProbeOutcome;
use betterlite_server_management::health_probe_settings::model_info::CatalogModelInfo;
use betterlite_server_management::health_probe_settings::targeting::{
    filter_deployments_by_id, health_check_eligible,
};
use tokio_util::task::TaskTracker;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::stores::deadline::within_deadline;

const NO_DATABASE_MESSAGE: &str =
    "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys";
const RANDOM_FAILED_MESSAGE: &str = "the health check random source failed";

pub struct DatabaseHealthProbe {
    pub database: DatabaseHandle,
    pub cycle: HealthCycleState,
    pub tasks: TaskTracker,
    pub deadline_seconds: f64,
}

impl DatabaseHealthProbe {
    pub async fn database_ready(&self) -> Result<(), ProbeFailure> {
        let Some(pool) = &self.database.store.pool else {
            return Err(ProbeFailure::internal(NO_DATABASE_MESSAGE.to_owned()));
        };
        let checked = within_deadline(
            "database health",
            self.deadline_seconds,
            writer_select_one(pool),
        )
        .await;
        match checked {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(ProbeFailure::internal(error.to_string())),
            Err(error) => Err(ProbeFailure::internal(error.to_string())),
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
