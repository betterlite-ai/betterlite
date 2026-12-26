use std::sync::Arc;

use betterlite_auth::reservation_cost::error::ModelInfoError;
use betterlite_auth::reservation_cost::{RouterDeployment, RouterModelInfo};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::cursor_responses_compat::ServedModelLookup;
use betterlite_logging::prometheus::failure::RequestedModelCatalog;
use betterlite_models::model_registration::JsonObject;
use betterlite_policy::response_retrieval::PolicyRouterView;
use betterlite_router::deployment_catalog::scope::litellm_model;

use crate::keepalive_interval::DeploymentLookup;
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::source;
use crate::stream_keepalive::wrapper::keepalive_object;
use crate::stream_keepalive::{JsonObject as KeepaliveParams, KeepaliveRouter};

// One request's read-only window onto the installed router, answering the five ports a crate outside the router reads.
#[derive(Debug)]
pub struct RouterView {
    pub(crate) router: Arc<ProxyRouter>,
}

// The result both cached metadata reads answer with.
type ReadResult = Result<Option<JsonObject>, ModelInfoError>;

// The deployment rows and the metadata the reservation estimator reads.
impl RouterModelInfo for RouterView {
    fn get_model_list(&self, model_name: &str) -> Result<Vec<RouterDeployment>, ModelInfoError> {
        let snapshot = self.router.catalog_snapshot();
        let indexes = self.router.indexes_snapshot();
        let queries = self.router.catalog_queries(&snapshot, &indexes);
        let rows = queries
            .lookup
            .get_model_list(Some(model_name), None)
            .map_err(|error| {
                tracing::debug!(%error, "the model list read failed");
                ModelInfoError::Unavailable
            })?;
        Ok(rows
            .iter()
            .map(|row| RouterDeployment {
                model_id: row.id().map(str::to_owned),
                backend_model: Some(litellm_model(row).to_owned()),
            })
            .collect())
    }

    fn cached_deployment_model_info(&self, model_id: &str, backend_model: &str) -> ReadResult {
        Ok(source::deployment_model_info(
            &self.router,
            model_id,
            backend_model,
        ))
    }

    fn cached_model_group_info(&self, model_name: &str) -> ReadResult {
        source::model_group_info(&self.router, model_name)
            .map(|info| info.map(|group| group.to_json()))
            .map_err(|error| {
                tracing::debug!(%error, "the model group info read failed");
                ModelInfoError::Unavailable
            })
    }
}

// The bound requested-model label: a name, a team public name and a wildcard route are three separate answers.
impl RequestedModelCatalog for RouterView {
    fn is_recognized_model(&self, model: &str) -> bool {
        let snapshot = self.router.catalog_snapshot();
        let indexes = self.router.indexes_snapshot();
        self.router
            .catalog_queries(&snapshot, &indexes)
            .is_recognized_model(model)
    }

    fn is_team_public_model(&self, model: &str) -> bool {
        let snapshot = self.router.catalog_snapshot();
        snapshot.team_public_model_names().contains(model)
    }

    fn matches_pattern_route(&self, model: &str) -> bool {
        let snapshot = self.router.catalog_snapshot();
        if snapshot.pattern_router.route(model, None).is_some() {
            return true;
        }
        snapshot
            .team_pattern_routers
            .values()
            .any(|patterns| patterns.router.route(model, None).is_some())
    }
}

// The policy engine's two reads: the group a deployment id belongs to and the alias map behind it.
impl PolicyRouterView for RouterView {
    fn deployment_model_name(&self, model_id: &str) -> Option<String> {
        let snapshot = self.router.catalog_snapshot();
        let indexes = self.router.indexes_snapshot();
        let queries = self.router.catalog_queries(&snapshot, &indexes);
        let deployment = queries.lookup.get_deployment(model_id).ok().flatten()?;
        Some(deployment.model_name.clone())
    }

    fn model_group_aliases(&self) -> Vec<(String, String)> {
        self.router.model_group_aliases()
    }
}

// The stream keepalive reads: one deployment's params by id and every row of a model group.
impl KeepaliveRouter for RouterView {
    fn deployment_params(&self, model_id: &str) -> Option<KeepaliveParams> {
        let snapshot = self.router.catalog_snapshot();
        let indexes = self.router.indexes_snapshot();
        let queries = self.router.catalog_queries(&snapshot, &indexes);
        let deployment = queries.lookup.get_deployment(model_id).ok().flatten()?;
        Some(keepalive_object(&deployment.litellm_params))
    }

    fn group_deployments(&self, model_name: Option<&str>) -> Vec<JsonValue> {
        let snapshot = self.router.catalog_snapshot();
        let indexes = self.router.indexes_snapshot();
        let queries = self.router.catalog_queries(&snapshot, &indexes);
        let Ok(rows) = queries.lookup.get_model_list(model_name, None) else {
            return Vec::new();
        };
        let mut deployments = Vec::with_capacity(rows.len());
        for spec in &rows {
            let row = spec.to_json();
            deployments.push(JsonValue::Object(
                keepalive_object(&row).into_iter().collect(),
            ));
        }
        deployments
    }
}

// The ttft keepalive reads the same group rows as the stream keepalive.
impl DeploymentLookup for RouterView {
    fn deployments_for(&self, model_name: &str) -> Vec<JsonValue> {
        self.group_deployments(Some(model_name))
    }
}

impl ServedModelLookup for RouterView {
    fn is_recognized_model(&self, model: &str) -> bool {
        RequestedModelCatalog::is_recognized_model(self, model)
    }

    fn is_team_public_model(&self, model: &str) -> bool {
        RequestedModelCatalog::is_team_public_model(self, model)
    }

    fn matches_model_pattern(&self, model: &str) -> bool {
        self.router
            .catalog_snapshot()
            .pattern_router
            .get_pattern_rows(model, (self.router.inferred)(model).as_deref())
            .is_some()
    }
}
