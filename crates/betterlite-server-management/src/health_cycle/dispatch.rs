use betterlite_router::deployment_identity::spec::DeploymentSpec;

use crate::health_cycle::concurrency::run_probes;
use crate::health_cycle::endpoints::{HealthCheckResult, separate_results};
use crate::health_cycle::ports::ProviderHealth;
use crate::health_cycle::probe::PreparedProbe;
use crate::health_cycle::telemetry::{CycleTrace, dispatch_summary};

// What _perform_health_check reads from its call: the transport, the display width, the concurrency cap and the cycle's logging context.
pub struct DispatchSettings<'settings> {
    pub provider: &'settings dyn ProviderHealth,
    pub details: bool,
    pub max_concurrency: Option<i64>,
    pub trace: CycleTrace<'settings>,
}

// _perform_health_check: dispatch every prepared probe, instrument the dispatch, then split the answers by outcome
#[must_use]
pub async fn perform_health_checks(
    checked: &[DeploymentSpec],
    prepared: &[PreparedProbe],
    settings: &DispatchSettings<'_>,
) -> HealthCheckResult {
    let (outcomes, mode, peak_in_flight) =
        run_probes(prepared, settings.provider, settings.max_concurrency).await;
    dispatch_summary(
        settings.trace,
        mode,
        checked.len(),
        settings.max_concurrency,
        peak_in_flight,
    );
    separate_results(
        &displayed_deployments(checked, prepared),
        &outcomes,
        settings.details,
    )
}

// LiteLLM edits the copied litellm_params in place before the call and builds the row from that dict, so a probe that ran shows its prepared params
fn displayed_deployments(
    checked: &[DeploymentSpec],
    prepared: &[PreparedProbe],
) -> Vec<DeploymentSpec> {
    checked
        .iter()
        .zip(prepared)
        .map(|(deployment, probe)| match probe {
            PreparedProbe::Ready { request, .. } => DeploymentSpec {
                model_name: deployment.model_name.clone(),
                litellm_params: request.params.clone(),
                model_info: deployment.model_info.clone(),
                extra: deployment.extra.clone(),
            },
            PreparedProbe::Skipped | PreparedProbe::Failed(_) => deployment.clone(),
        })
        .collect()
}
