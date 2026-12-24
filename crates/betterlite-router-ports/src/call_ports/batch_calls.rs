mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_clients::lookup::provider_credentials;
use betterlite_sdk::router_batch_calls::DeploymentCredentials;
use betterlite_sdk::router_completion::types::RouterError;

use crate::router_source::RouterSource;

// B303's get_deployment_credentials_with_provider over the serving router; stored is litellm.credential_list by credential name.
pub struct BatchCredentialsAdapter {
    pub source: Arc<dyn RouterSource>,
    pub stored: BTreeMap<String, JsonObject>,
}

impl DeploymentCredentials for BatchCredentialsAdapter {
    fn credentials_with_provider(&self, model_id: &str) -> Result<Option<JsonObject>, RouterError> {
        let router = self.source.current().map_err(RouterError::from)?;
        let catalog = router.catalog_snapshot();
        provider_credentials(&catalog, model_id, None, &self.stored)
            .map_err(|error| RouterError::from(error.to_string()))
    }
}
