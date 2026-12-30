use super::support::text_of;
use crate::completion_ports::error_classes::pre_call_error;
use crate::completion_ports::errors::deployment_spec;
use crate::router_source::RouterSource;
use betterlite_router::static_eligibility::optional::{DeploymentPreCallCheck, PreCallChecks};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{Deployment, RouterError};
use betterlite_sdk::router_single_calls::ports::PreCallChecks as PreCallChecksPort;
use std::sync::Arc;
#[derive(Default)]
pub struct PreCallConfig {
    pub checks: Vec<Arc<dyn DeploymentPreCallCheck>>,
}
pub struct PreCallChecksAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<PreCallConfig>,
}
impl PreCallChecksPort for PreCallChecksAdapter {
    fn check(&self, deployment: &Deployment, request: &RequestMap) -> Result<(), RouterError> {
        let _router = self.source.current()?;
        let spec = deployment_spec(deployment)?;
        let checks: Vec<&dyn DeploymentPreCallCheck> =
            self.config.checks.iter().map(Arc::as_ref).collect();
        let model = text_of(&deployment.litellm_params, "model").unwrap_or_default();
        PreCallChecks {
            deployment: &spec,
            request,
            checks: &checks,
        }
        .run()
        .map_err(|error| pre_call_error(&error, model))
    }
}
