mod tests;

use crate::cooldown_state::filter::{HealthRouting, without_cooling_down, without_unhealthy};
use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_core::candidates::CandidateSet;
use crate::router_core::error::RoutingError;
use crate::router_core::route::{RouteContext, RouteKind};

pub(super) const CONFIGURED: bool = true;

// the health filter runs before the cooldown filter; only an eligibility probe drops the all-unhealthy safety net
pub(super) async fn apply(
    candidates: CandidateSet,
    route: &RouteContext<'_>,
) -> Result<CandidateSet, RoutingError> {
    let health = route.services.health_inputs().await;
    let routing = HealthRouting {
        enabled: health.enabled,
        has_allowed_fails_policy: health.has_allowed_fails_policy,
        scoped_groups: health.scoped_groups.as_ref(),
    };
    let deployments = without_unhealthy(
        candidates.deployments,
        &health.unhealthy,
        routing,
        route.policy.kind == RouteKind::HealthProbe,
    );
    let model_ids: Vec<String> = deployments
        .iter()
        .filter_map(DeploymentSpec::id)
        .map(str::to_owned)
        .collect();
    let cooling = route.services.cooling_deployments(&model_ids).await;
    let kept = without_cooling_down(deployments.clone(), &cooling);
    if kept.is_empty() && health.enabled && health.has_allowed_fails_policy {
        tracing::warn!(
            "All deployments in cooldown via health-check routing, bypassing cooldown filter"
        );
        return Ok(CandidateSet { deployments });
    }
    Ok(CandidateSet { deployments: kept })
}
