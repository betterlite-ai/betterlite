use std::sync::Arc;

use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::static_eligibility::optional::{DeploymentPreCallCheck, PreCallChecks};
use betterlite_sdk::router_completion::types::{Deployment, RouterError};

use super::RoutingAdapter;
use crate::completion_ports::error_classes::pre_call_error;
use crate::completion_ports::errors::{deployment_spec, text};

// B364's static eligibility checks over the deployment the route picked.
impl RoutingAdapter {
    fn pre_call_parts(
        &self,
        deployment: &Deployment,
    ) -> Result<(DeploymentSpec, Vec<&dyn DeploymentPreCallCheck>), RouterError> {
        let checks: Vec<&dyn DeploymentPreCallCheck> =
            self.config.checks.iter().map(Arc::as_ref).collect();
        Ok((deployment_spec(deployment)?, checks))
    }

    pub(super) async fn run_check(&self, deployment: &Deployment) -> Result<(), RouterError> {
        let router = self.source.current()?;
        let (spec, checks) = self.pre_call_parts(deployment)?;
        let snapshot = router.catalog_snapshot();
        let pre_call = PreCallChecks {
            deployment: &spec,
            checks: &checks,
        };
        let model = text(&deployment.litellm_params, "model").unwrap_or_default();
        let checked = pre_call.run_async(
            self.config.cooldown.as_ref(),
            &router.catalog_queries(&snapshot).lookup,
            self.config.cooldown_time,
        );
        checked.await.map_err(|error| pre_call_error(&error, model))
    }

    pub(super) fn run_sync_check(&self, deployment: &Deployment) -> Result<(), RouterError> {
        let _router = self.source.current()?;
        let (spec, checks) = self.pre_call_parts(deployment)?;
        let model = text(&deployment.litellm_params, "model").unwrap_or_default();
        PreCallChecks {
            deployment: &spec,
            checks: &checks,
        }
        .run()
        .map_err(|error| pre_call_error(&error, model))
    }
}
