use super::timeouts::{apply_defaults, blocking_timeout, passthrough_timeout};
use crate::completion_ports::clients::{RequestUpdateMode, credential_deployment, update_request};
use crate::router_source::RouterSource;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_attempts::metadata::router_metadata_key;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{Deployment, RouterError};
use betterlite_sdk::router_generic::ports::GenericDeployments;
use std::sync::Arc;
const GENERIC_FUNCTION: &str = "_ageneric_api_call_with_fallbacks";
const ALIAS_MARKER_KEY: &str = "_alias_marker_forwarded_params";
#[derive(Default)]
pub struct DeploymentsConfig {
    pub default_litellm_params: JsonObject,
    pub timeout: Option<f64>,
    pub request_timeout: Option<f64>,
    pub stream_timeout: Option<f64>,
    pub explicit_timeout: Option<f64>,
    pub configured_request_timeout: Option<f64>,
    pub pass_through_timeout: Option<f64>,
}
pub struct GenericDeploymentsAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<DeploymentsConfig>,
}
impl GenericDeployments for GenericDeploymentsAdapter {
    fn update(
        &self,
        deployment: &Deployment,
        request: &mut RequestMap,
        function_name: &str,
    ) -> Result<(), RouterError> {
        let _router = self.source.current()?;
        request.shift_remove(ALIAS_MARKER_KEY);
        let metadata_key = router_metadata_key(Some(function_name));
        let adjusted = credential_deployment(deployment, request, metadata_key)?;
        let active = adjusted.as_ref().unwrap_or(deployment);
        update_request(active, request, metadata_key, RequestUpdateMode::Generic);
        let timeout = if function_name == GENERIC_FUNCTION {
            passthrough_timeout(request, &active.litellm_params, &self.config)?
        } else {
            blocking_timeout(request, &active.litellm_params, &self.config)?
        };
        request.insert(String::from("timeout"), timeout);
        apply_defaults(request, metadata_key, &self.config.default_litellm_params)?;
        Ok(())
    }
}
