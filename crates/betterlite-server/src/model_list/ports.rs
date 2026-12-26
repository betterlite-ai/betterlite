use betterlite_auth::auth_context_sources::claude::RouterNames;
use betterlite_auth::auth_model_lists::fallbacks::{FallbackError, FallbackGroups};
use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_plans::chains::fallback_model_names;
use betterlite_router_ports::proxy_router::model_info::RouterModelInfoLookup as _;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_listing::info::{ModelInfoLookupError, ModelInfoSource};

use crate::state::auth_model_lists::deployments::RouterListing;

// litellm.get_model_info over the live router's cost map, the read create_model_info_response makes per row; a proxy with no router yet has no reader
pub(super) struct RouterCostMap<'router> {
    pub(super) router: Option<&'router ProxyRouter>,
}

impl ModelInfoSource for RouterCostMap<'_> {
    fn model_info(&self, model: &str) -> Result<Option<JsonObject>, ModelInfoLookupError> {
        Ok(self
            .router
            .and_then(|router| router.model_info(model, None)))
    }

    // is_generalized_model_info: a key the cost map lacks that a capability rule answered for
    fn is_generalized(&self, info: &JsonObject) -> bool {
        let (Some(router), Some(Json::Text(key))) = (self.router, info.get("key")) else {
            return false;
        };
        let resolution = router.lookup.resolution();
        !router.cost_map_snapshot().entries.contains_key(key)
            && resolution
                .catalog
                .generalizations
                .match_capabilities(key)
                .is_some()
    }
}

// get_fallback_model_group over the live router's provider names; get_all_fallbacks lists none without a router
pub(super) struct RouterFallbacks<'router> {
    pub(super) router: Option<&'router ProxyRouter>,
}

impl FallbackGroups for RouterFallbacks<'_> {
    fn fallback_group(
        &self,
        chain: &[FallbackChainEntry],
        model: &str,
    ) -> Result<Option<Vec<String>>, FallbackError> {
        let Some(router) = self.router else {
            return Ok(None);
        };
        Ok(fallback_model_names(
            chain,
            model,
            &router.lookup.resolution(),
        ))
    }
}

// ClaudeCodeRoutingNames' router half: the group aliases, the deployment ids and the routes a name reaches
impl RouterNames for RouterListing<'_> {
    fn model_group_alias_contains(&self, name: &str) -> bool {
        self.router.aliases.contains_key(name)
    }

    fn has_model_id(&self, name: &str) -> bool {
        self.router.catalog_snapshot().id_index.contains_key(name)
    }

    fn candidate_model_ids_for_route(&self, name: &str, team_id: Option<&str>) -> Vec<String> {
        let snapshot = self.router.catalog_snapshot();
        let queries = self.router.catalog_queries(&snapshot);
        match queries.lookup.candidate_model_ids(name, team_id) {
            Ok(ids) => ids.into_iter().collect(),
            Err(error) => {
                tracing::error!(%error, "the router's candidate model ids could not be read");
                Vec::new()
            }
        }
    }
}
