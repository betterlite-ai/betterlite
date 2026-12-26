use std::sync::Arc;

use betterlite_models::resolution::{CatalogTables, ResolutionRequest, resolve};
use betterlite_router::deployment_identity::spec::DeploymentSpec;

use super::json::text;
use crate::failure_hook::ports::{DeploymentCatalog, ListedDeployment};
use crate::proxy_logging::hook_ports::deployments::read_catalog;
use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;

// Shared's llm_router slot, read on every call, so a router a config reload installs is the one asked
pub struct RouterDeployments {
    router: Arc<RouterHandle>,
    tables: CatalogTables,
}

impl RouterDeployments {
    #[must_use]
    pub fn new(state: &ServerState) -> Self {
        Self {
            router: Arc::clone(&state.shared.router),
            tables: CatalogTables::new(Arc::clone(&state.shared.model_cost)),
        }
    }

    // litellm.get_llm_provider(model, custom_llm_provider)[1]; a model it cannot map has no provider
    fn provider(&self, model: &str, custom_llm_provider: Option<&str>) -> Option<String> {
        let request = ResolutionRequest {
            model,
            custom_llm_provider,
            api_base: None,
            api_key: None,
        };
        let snapshot = self.tables.model_cost.load();
        resolve(&request, &self.tables.context(&snapshot))
            .map(|resolved| resolved.provider.slug().to_owned())
            .inspect_err(|error| {
                tracing::debug!(%error, model, "the deployment's provider did not resolve");
            })
            .ok()
    }

    fn listed(&self, spec: &DeploymentSpec) -> ListedDeployment {
        let model = text(spec.litellm_params.get("model")).unwrap_or_default();
        let custom_llm_provider = text(spec.litellm_params.get("custom_llm_provider"));
        let model_info = serde_json::to_value(&spec.model_info)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        ListedDeployment {
            provider: self.provider(&model, custom_llm_provider.as_deref()),
            model_info,
            model,
        }
    }
}

impl DeploymentCatalog for RouterDeployments {
    // Router.get_model_list(model_name, team_id); no router answers nothing, as llm_router None does
    fn get_model_list(&self, model_group: &str, team_id: Option<&str>) -> Vec<ListedDeployment> {
        read_catalog(&self.router, |lookup| {
            lookup
                .get_model_list(Some(model_group), team_id)
                .map(|rows| rows.iter().map(|spec| self.listed(spec)).collect())
        })
        .unwrap_or_default()
    }
}
