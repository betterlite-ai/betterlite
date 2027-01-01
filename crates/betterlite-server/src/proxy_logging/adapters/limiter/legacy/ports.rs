use std::sync::Arc;

use betterlite_auth::rejection_provider::{DeploymentSnapshot, ProviderResolution, SnapshotError};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ResolutionError, ResolutionRequest, ResolvedModel, resolve};

use crate::proxy_router::handle::RouterHandle;

pub(super) struct HandleProviderResolution {
    pub(super) router: Arc<RouterHandle>,
}

impl ProviderResolution for HandleProviderResolution {
    fn resolve(&self, model: &str) -> Result<ResolvedModel, ResolutionError> {
        let Some(router) = self.router.get() else {
            return Err(ResolutionError::MissingProvider {
                model: model.to_owned(),
            });
        };
        let cost_snapshot = router.lookup.model_cost.load();
        let router_resolution = router.lookup.resolution(&cost_snapshot);
        let request = ResolutionRequest {
            model,
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        resolve(&request, &router_resolution)
    }
}

pub(super) struct HandleDeploymentSnapshot {
    pub(super) router: Arc<RouterHandle>,
}

impl DeploymentSnapshot for HandleDeploymentSnapshot {
    fn model_list(&self) -> Result<Option<Arc<[Json]>>, SnapshotError> {
        let Some(router) = self.router.get() else {
            return Ok(None);
        };
        let snapshot = router.catalog_snapshot();
        let mut rows = Vec::with_capacity(snapshot.models.len());
        for spec in &snapshot.models {
            let mut params = JsonObject::new();
            if let Some(model) = spec.litellm_params.get("model") {
                params.insert("model".to_owned(), model.clone());
            }
            let mut row = JsonObject::new();
            row.insert("model_name".to_owned(), Json::Text(spec.model_name.clone()));
            row.insert("litellm_params".to_owned(), Json::Object(params));
            rows.push(Json::Object(row));
        }
        Ok(Some(Arc::from(rows)))
    }
}
