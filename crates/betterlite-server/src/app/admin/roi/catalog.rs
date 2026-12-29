use std::sync::Arc;

use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::fields::text;

use crate::proxy_router::handle::RouterHandle;
use crate::roi_settings::deployments::{
    RouterCatalog, RouterEstimatorDeployment, RouterEstimatorModelInfo, RouterEstimatorParams,
};

// llm_router as LiteLLM's ROI module reads it: the router installed at the read, and nothing before one is
pub(super) struct LiveRouter {
    pub(super) handle: Arc<RouterHandle>,
}

impl RouterCatalog for LiveRouter {
    fn model_names(&self) -> Vec<String> {
        let Some(router) = self.handle.get() else {
            return Vec::new();
        };
        let snapshot = router.catalog_snapshot();
        let names = router
            .catalog_queries(&snapshot, &router.indexes_snapshot())
            .lookup
            .get_model_names(None);
        names.unwrap_or_else(|error| {
            tracing::warn!(%error, "the ROI calculator could not read the router's model names");
            Vec::new()
        })
    }

    fn deployments(&self, model_group: &str) -> Vec<RouterEstimatorDeployment> {
        let Some(router) = self.handle.get() else {
            return Vec::new();
        };
        let snapshot = router.catalog_snapshot();
        let rows = router
            .catalog_queries(&snapshot, &router.indexes_snapshot())
            .lookup
            .get_model_list(Some(model_group), None);
        match rows {
            Ok(found) => found.iter().map(estimator_deployment).collect(),
            Err(error) => {
                tracing::warn!(%error, "the ROI calculator could not read the router's deployments");
                Vec::new()
            }
        }
    }
}

// the fields _RouterEstimatorDeployment validates out of a router row's litellm_params and model_info
fn estimator_deployment(row: &DeploymentSpec) -> RouterEstimatorDeployment {
    let params = &row.litellm_params;
    RouterEstimatorDeployment {
        litellm_params: RouterEstimatorParams {
            model: text(params, "model").map(str::to_owned),
            base_model: text(params, "base_model").map(str::to_owned),
            custom_llm_provider: text(params, "custom_llm_provider").map(str::to_owned),
        },
        model_info: Some(RouterEstimatorModelInfo {
            base_model: text(&row.model_info, "base_model").map(str::to_owned),
        }),
    }
}
