use betterlite_router::deployment_identity::spec::DeploymentSpec;

use crate::health::router::deployment_id;
use crate::health_cycle::concurrency::run_probes;
use crate::health_cycle::endpoints::{HealthCheckResult, separate_rows};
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
    // LiteLLM edits the copied litellm_params in place before the call and builds the row from that dict, so a probe that ran shows its prepared params
    let rows = checked
        .iter()
        .zip(prepared)
        .map(|(deployment, probe)| match probe {
            PreparedProbe::Ready { request, .. } => (&request.params, deployment_id(deployment)),
            PreparedProbe::Skipped | PreparedProbe::Failed(_) => {
                (&deployment.litellm_params, deployment_id(deployment))
            }
        });
    separate_rows(rows, &outcomes, settings.details)
}
