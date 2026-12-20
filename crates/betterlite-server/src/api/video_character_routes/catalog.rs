use std::sync::Arc;

use axum::response::Response;
use betterlite_core::api::video_router_calls::route::VideoRouteView;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_credentials::selection::{
    deployment_usable_by_team, is_deployment_blocked,
};

use super::Routes;
use super::input::Resolver;
use crate::api::vector_file_routes::failure::internal_error;
use crate::proxy_router::router::ProxyRouter;
use crate::routing::simple_shuffle::pick_matching;

pub(super) struct Catalog {
    router: Arc<ProxyRouter>,
    snapshot: Arc<DeploymentCatalog>,
}

impl Routes {
    pub(super) fn catalog(&self) -> Result<Option<Arc<Catalog>>, Box<Response>> {
        let router = match self.server.shared.router.get() {
            Some(active) => active,
            None => match &self.standby {
                Some(Ok(configured)) => Arc::clone(configured),
                Some(Err(source)) => {
                    tracing::error!(%source,"video catalog unavailable");
                    return Err(Box::new(internal_error()));
                }
                None => return Ok(None),
            },
        };
        let snapshot = router.catalog_snapshot();
        Ok(Some(Arc::new(Catalog { router, snapshot })))
    }
}

impl Resolver for Catalog {
    fn resolve(&self, id: &str) -> Option<String> {
        self.router
            .catalog_queries(&self.snapshot)
            .lookup
            .resolve_model_name(Some(id))
            .inspect_err(|source| tracing::warn!(%source,"character model lookup failed"))
            .ok()
            .flatten()
    }
}

impl VideoRouteView for Catalog {
    fn is_recognized_model(&self, model: &str) -> bool {
        self.router
            .catalog_queries(&self.snapshot)
            .is_recognized_model(model)
    }

    fn map_team_model(&self, model: &str, team_id: &str) -> Option<String> {
        self.router
            .catalog_queries(&self.snapshot)
            .map_team_model(Some(model), team_id)
            .inspect_err(|source| tracing::warn!(%source,"team model lookup failed"))
            .ok()
            .flatten()
    }

    fn team_public_model_names_has(&self, model: &str) -> bool {
        self.snapshot.team_public_model_names().contains(model)
    }

    fn model_names_has(&self, model: &str) -> bool {
        self.snapshot.model_names.contains(model)
    }

    fn pass_through_all_models(&self) -> bool {
        false
    }

    fn has_default_or_pattern(&self) -> bool {
        self.snapshot
            .model_names
            .iter()
            .any(|name| name.contains('*'))
    }

    fn deployment_names_has(&self, model: &str) -> bool {
        self.snapshot
            .deployment_names
            .iter()
            .any(|name| name == model)
    }
}

impl Catalog {
    pub(super) fn choose<'call>(
        &self,
        executor: &'call ChatExecutor,
        model: &str,
        team: Option<&str>,
        specific: bool,
    ) -> Option<&'call ChatDeployment> {
        let queries = self.router.catalog_queries(&self.snapshot);
        let rows = if specific {
            self.snapshot
                .models
                .iter()
                .filter(|row| litellm_model(row) == model)
                .cloned()
                .collect()
        } else if let Some(row) = queries.lookup.get_deployment(model).ok().flatten() {
            vec![row.clone()]
        } else {
            queries.lookup.get_model_list(Some(model), team).ok()?
        };
        let candidates: Vec<_> = executor
            .deployments
            .iter()
            .filter(|deployment| {
                rows.iter().any(|row| {
                    deployment_usable_by_team(row, team)
                        && !is_deployment_blocked(row)
                        && row.id() == Some(deployment.model_id.as_str())
                })
            })
            .collect();
        pick_matching(executor, model, &candidates, "a character model").ok()
    }
}
