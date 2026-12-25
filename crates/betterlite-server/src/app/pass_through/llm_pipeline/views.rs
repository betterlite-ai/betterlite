use std::sync::Arc;

use betterlite_core::api::video_router_calls::route::VideoRouteView;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels;

use crate::router_views::RouterViews;

// The router questions route_llm_request asks, over the shared router handle; with no router installed every answer is no
pub struct RouteViews {
    pub views: Arc<RouterViews>,
}

// get_model_list for the model and team, then _are_all_deployments_blocked
impl BlockedModels for RouteViews {
    fn all_blocked(&self, model: &str, team_id: Option<&str>) -> bool {
        BlockedModels::all_blocked(self.views.as_ref(), model, team_id)
    }
}

impl VideoRouteView for RouteViews {
    fn is_recognized_model(&self, model: &str) -> bool {
        let Some(router) = self.views.handle.get() else {
            return false;
        };
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        router
            .catalog_queries(&snapshot, &indexes)
            .is_recognized_model(model)
    }

    // a failed team lookup maps nothing, as LiteLLM's lookup answers None
    fn map_team_model(&self, model: &str, team_id: &str) -> Option<String> {
        let router = self.views.handle.get()?;
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let queries = router.catalog_queries(&snapshot, &indexes);
        match queries.map_team_model(Some(model), team_id) {
            Ok(mapped) => mapped,
            Err(error) => {
                tracing::warn!(%error, "the pass-through team model lookup failed");
                None
            }
        }
    }

    fn team_public_model_names_has(&self, model: &str) -> bool {
        let Some(router) = self.views.handle.get() else {
            return false;
        };
        router
            .catalog_snapshot()
            .team_public_model_names()
            .contains(model)
    }

    fn model_names_has(&self, model: &str) -> bool {
        let Some(router) = self.views.handle.get() else {
            return false;
        };
        router.catalog_snapshot().model_names.contains(model)
    }

    // router_settings.router_general_settings is not a config key betterlite reads, so RouterGeneralSettings keeps its False default
    fn pass_through_all_models(&self) -> bool {
        false
    }

    // the proxy never sets default_deployment, and add_pattern registers exactly the starred model names
    fn has_default_or_pattern(&self) -> bool {
        let Some(router) = self.views.handle.get() else {
            return false;
        };
        let snapshot = router.catalog_snapshot();
        snapshot.model_names.iter().any(|name| name.contains('*'))
    }

    fn deployment_names_has(&self, model: &str) -> bool {
        let Some(router) = self.views.handle.get() else {
            return false;
        };
        let snapshot = router.catalog_snapshot();
        snapshot.deployment_names.iter().any(|name| name == model)
    }
}
