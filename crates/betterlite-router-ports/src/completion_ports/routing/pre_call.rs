use std::sync::Arc;

use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::static_eligibility::optional::{DeploymentPreCallCheck, PreCallChecks};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{Deployment, RouterError};

use super::RoutingAdapter;
use crate::completion_ports::error_classes::pre_call_error;
use crate::completion_ports::errors::{deployment_spec, text};

// B364's static eligibility checks over the deployment the route picked.
fn pre_call_parts<'adapter>(
    adapter: &'adapter RoutingAdapter,
    deployment: &Deployment,
) -> Result<(DeploymentSpec, Vec<&'adapter dyn DeploymentPreCallCheck>), RouterError> {
    let checks: Vec<&dyn DeploymentPreCallCheck> =
        adapter.config.checks.iter().map(Arc::as_ref).collect();
    Ok((deployment_spec(deployment)?, checks))
}

pub(super) async fn run_check(
    adapter: &RoutingAdapter,
    deployment: &Deployment,
    request: &RequestMap,
) -> Result<(), RouterError> {
    let router = adapter.source.current()?;
    let (spec, checks) = pre_call_parts(adapter, deployment)?;
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let pre_call = PreCallChecks {
        deployment: &spec,
        request,
        checks: &checks,
    };
    let model = text(&deployment.litellm_params, "model").unwrap_or_default();
    let cooldown_time = router.applied_settings().cooldown_time;
    let checked = pre_call.run_async(
        adapter.config.cooldown.as_ref(),
        &router.catalog_queries(&snapshot, &indexes).lookup,
        cooldown_time.unwrap_or(adapter.config.cooldown_time),
    );
    checked.await.map_err(|error| pre_call_error(&error, model))
}

pub(super) fn run_sync_check(
    adapter: &RoutingAdapter,
    deployment: &Deployment,
    request: &RequestMap,
) -> Result<(), RouterError> {
    let _router = adapter.source.current()?;
    let (spec, checks) = pre_call_parts(adapter, deployment)?;
    let model = text(&deployment.litellm_params, "model").unwrap_or_default();
    PreCallChecks {
        deployment: &spec,
        request,
        checks: &checks,
    }
    .run()
    .map_err(|error| pre_call_error(&error, model))
}
