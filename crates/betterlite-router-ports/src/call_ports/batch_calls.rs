mod tests;

use std::sync::Arc;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ResolutionRequest, ResolvedModel, resolve};
use betterlite_router::deployment_credentials::resolve::credentials_with_provider;
use betterlite_sdk::router_batch_calls::{DeploymentCredentials, LlmProviderLookup};
use betterlite_sdk::router_completion::types::RouterError;

use crate::router_source::RouterSource;

// B303's get_deployment_credentials_with_provider over the serving router; credentials reads litellm.credential_list as it is at each call.
pub struct BatchCredentialsAdapter {
    pub source: Arc<dyn RouterSource>,
    pub credentials: Arc<dyn Fn() -> CredentialSnapshot + Send + Sync>,
}

impl DeploymentCredentials for BatchCredentialsAdapter {
    fn credentials_with_provider(&self, model_id: &str) -> Result<Option<JsonObject>, RouterError> {
        let router = self.source.current().map_err(RouterError::from)?;
        let catalog = router.catalog_snapshot();
        let stored = (self.credentials)();
        let resolved = credentials_with_provider(&catalog, model_id, None, &stored)
            .map_err(|error| RouterError::from(error.to_string()))?;
        Ok(resolved.map(|found| found.fields))
    }
}

// B014's get_llm_provider over the serving router's resolution context; a failure is the BadRequestError it raises.
pub struct LlmProviderAdapter {
    pub source: Arc<dyn RouterSource>,
}

impl LlmProviderLookup for LlmProviderAdapter {
    fn get_llm_provider(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Result<ResolvedModel, RouterError> {
        let router = self.source.current().map_err(RouterError::from)?;
        let request = ResolutionRequest {
            model,
            custom_llm_provider,
            api_base: None,
            api_key: None,
        };
        resolve(
            &request,
            &router.lookup.resolution(&router.lookup.model_cost.load()),
        )
        .map_err(|error| {
            let failure = error.get_llm_provider_failure(model);
            let details = ResponseDetails::for_provider(failure.message, Some(failure.model), "");
            RouterError::from(ErrorClass::BadRequest(Box::new(details)))
        })
    }
}
