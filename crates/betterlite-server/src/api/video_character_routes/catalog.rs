use std::{slice, sync::Arc};

use axum::response::Response;
use betterlite_core::api::video_router_calls::route::VideoRouteView;
use betterlite_openai::chat::{deployment::ChatDeployment, execution::ChatExecutor};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_credentials::selection::{
    deployment_usable_by_team, is_deployment_blocked,
};

use betterlite_router_ports::proxy_router::indexes::RouterIndexes;

use super::{Routes, input::Resolver};
use crate::api::vector_file_routes::failure::internal_error;
use crate::proxy_router::router::ProxyRouter;
use crate::routing::simple_shuffle::pick_matching;

pub(super) struct Catalog {
    pub(super) router: Arc<ProxyRouter>,
    snapshot: Arc<DeploymentCatalog>,
    indexes: Arc<RouterIndexes>,
}

impl Routes {
    pub(super) fn catalog(&self) -> Result<Option<Arc<Catalog>>, Box<Response>> {
        let router = match (self.server.shared.router.get(), &self.standby) {
            (Some(active), _) => active,
            (None, Some(configured)) => Arc::clone(configured),
            (None, None) if self.server.config.model_list.is_empty() => return Ok(None),
            (None, None) => return Err(Box::new(internal_error())),
        };
        let snapshot = router.catalog_snapshot();
        Ok(Some(Arc::new(Catalog {
            indexes: router.indexes_snapshot(),
            router,
            snapshot,
        })))
    }
}

impl Resolver for Catalog {
    fn resolve(&self, id: &str) -> Option<String> {
        let lookup = self
            .router
            .catalog_queries(&self.snapshot, &self.indexes)
            .lookup;
        lookup
            .resolve_model_name(Some(id))
            .inspect_err(|source| tracing::warn!(%source,"character model lookup failed"))
            .ok()
            .flatten()
    }
}

impl VideoRouteView for Catalog {
    fn is_recognized_model(&self, model: &str) -> bool {
        let queries = self.router.catalog_queries(&self.snapshot, &self.indexes);
        queries.is_recognized_model(model)
    }

    fn map_team_model(&self, model: &str, team_id: &str) -> Option<String> {
        let queries = self.router.catalog_queries(&self.snapshot, &self.indexes);
        queries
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
        let names = &self.snapshot.model_names;
        names.iter().any(|name| name.contains('*'))
    }

    fn deployment_names_has(&self, model: &str) -> bool {
        let names = &self.snapshot.deployment_names;
        names.iter().any(|name| name == model)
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
        let lookup = self
            .router
            .catalog_queries(&self.snapshot, &self.indexes)
            .lookup;
        let group;
        let rows = if specific {
            self.snapshot.models.as_slice()
        } else if let Some(row) = lookup.get_deployment(model).ok().flatten() {
            slice::from_ref(row)
        } else {
            group = lookup.get_model_list(Some(model), team).ok()?;
            &group
        };
        let candidates: Vec<_> = executor
            .deployments
            .iter()
            .filter(|deployment| {
                rows.iter().any(|row| {
                    row.id() == Some(deployment.model_id.as_str())
                        && (!specific || litellm_model(row) == model)
                        && deployment_usable_by_team(row, team)
                        && !is_deployment_blocked(row)
                })
            })
            .collect();
        pick_matching(executor, model, &candidates, "a character model").ok()
    }
}
