use std::sync::Arc;

use betterlite_auth::auth_limit_inputs::deployment::{
    DeploymentLimitCatalog, DeploymentLimitValue, DeploymentLimits,
};
use betterlite_models::decisions::Json;

use crate::proxy_router::handle::RouterHandle;

pub struct HandleDeploymentLimitCatalog {
    pub router: Arc<RouterHandle>,
}

impl DeploymentLimitCatalog for HandleDeploymentLimitCatalog {
    fn model_list(&self, model_name: &str) -> Option<Vec<DeploymentLimits>> {
        let router = self.router.get()?;
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let queries = router.catalog_queries(&snapshot, &indexes);
        let Ok(specs) = queries.lookup.get_model_list(Some(model_name), None) else {
            return Some(Vec::new());
        };
        Some(
            specs
                .into_iter()
                .map(|deployment| DeploymentLimits {
                    default_api_key_rpm_limit: limit_value(
                        deployment.litellm_params.get("default_api_key_rpm_limit"),
                    ),
                    default_api_key_tpm_limit: limit_value(
                        deployment.litellm_params.get("default_api_key_tpm_limit"),
                    ),
                })
                .collect(),
        )
    }
}

fn limit_value(value: Option<&Json>) -> Option<DeploymentLimitValue> {
    value
        .filter(|present| !matches!(**present, Json::Null))
        .map(DeploymentLimitValue::from)
}
