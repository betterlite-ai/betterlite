use std::sync::Arc;

use async_trait::async_trait;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::deployment_identity::spec::DeploymentSpec;

use crate::guardrails::pipeline_slots::model_guardrails::{
    Deployment, DeploymentGuardrails, merge_model_level_guardrails,
};
use crate::pre_call::ports::GuardrailMerge;
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::router::ProxyRouter;

const GUARDRAILS: &str = "guardrails";

// _check_and_merge_model_level_guardrails on the pre-call path, which never trusts a client's model_info.id
pub(super) struct ModelGuardrailMerge {
    pub(super) router: Arc<RouterHandle>,
}

#[async_trait]
impl GuardrailMerge for ModelGuardrailMerge {
    async fn merge(&self, data: JsonMap, model_alias: Option<&str>) -> JsonMap {
        let Some(router) = self.router.get() else {
            return data;
        };
        let deployments = RouterDeployments { router };
        match merge_model_level_guardrails(&data, Some(&deployments), false, model_alias) {
            Ok(merged) => merged,
            Err(error) => {
                tracing::error!(%error, "the model-level guardrails were not merged into the pre-call request data");
                data
            }
        }
    }
}

// llm_router.get_deployment and get_model_list, reduced to the guardrails each deployment's litellm_params carry
pub(super) struct RouterDeployments {
    pub(super) router: Arc<ProxyRouter>,
}

impl DeploymentGuardrails for RouterDeployments {
    fn get_deployment(&self, model_id: &str) -> Option<Deployment> {
        let snapshot = self.router.catalog_snapshot();
        let queries = self.router.catalog_queries(&snapshot);
        let found = queries.lookup.get_deployment(model_id).ok().flatten()?;
        Some(guardrails_of(found))
    }

    fn get_model_list(&self, model_name: &str, team_id: Option<&str>) -> Vec<Deployment> {
        let snapshot = self.router.catalog_snapshot();
        let queries = self.router.catalog_queries(&snapshot);
        match queries.lookup.get_model_list(Some(model_name), team_id) {
            Ok(rows) => rows.iter().map(guardrails_of).collect(),
            Err(error) => {
                tracing::debug!(%error, "the model list read for the model-level guardrails failed");
                Vec::new()
            }
        }
    }
}

fn guardrails_of(spec: &DeploymentSpec) -> Deployment {
    let guardrails = spec
        .litellm_params
        .get(GUARDRAILS)
        .and_then(|value| serde_json::to_value(value).ok());
    Deployment { guardrails }
}
