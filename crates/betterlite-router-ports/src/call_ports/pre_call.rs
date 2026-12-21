use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::RateLimitDetails;
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::static_eligibility::optional::{
    DeploymentPreCallCheck, PreCallChecks, PreCallError,
};
use betterlite_sdk::router_completion::types::{Deployment, RouterError};
use betterlite_sdk::router_single_calls::ports::PreCallChecks as PreCallChecksPort;

use super::errors::failure_context;
use super::support::text_of;
use crate::router_source::RouterSource;

#[derive(Default)]
pub struct PreCallConfig {
    pub checks: Vec<Arc<dyn DeploymentPreCallCheck>>,
}

pub struct PreCallChecksAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<PreCallConfig>,
}

fn pre_call_error(error: PreCallError, model: &str) -> RouterError {
    match error {
        PreCallError::RateLimited { .. } => {
            let context = failure_context(error.to_string(), Some(model.to_owned()), String::new());
            RouterError::from(ErrorClass::RateLimit(Box::new(RateLimitDetails {
                context,
                category: RateLimitCategory::VendorRateLimit,
                dimension: None,
                headers: BTreeMap::new(),
            })))
        }
        PreCallError::Failed { .. } => RouterError::from(error.to_string()),
    }
}

impl PreCallChecksPort for PreCallChecksAdapter {
    fn check(&self, deployment: &Deployment) -> Result<(), RouterError> {
        let _router = self.source.current()?;
        let spec = DeploymentSpec::new(
            deployment.model_name.clone(),
            deployment.litellm_params.clone(),
            deployment.model_info.clone(),
            JsonObject::new(),
            String::new,
        )
        .map_err(|error| RouterError::from(error.to_string()))?;
        let checks: Vec<&dyn DeploymentPreCallCheck> =
            self.config.checks.iter().map(Arc::as_ref).collect();
        PreCallChecks {
            deployment: &spec,
            checks: &checks,
        }
        .run()
        .map_err(|error| {
            let model = text_of(&deployment.litellm_params, "model").unwrap_or_default();
            pre_call_error(error, model)
        })
    }
}
