use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::scope::all_deployments;
use betterlite_router::deployment_catalog::types::CandidateView;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::targets::target_model_group;
use betterlite_router::passthrough_selection::error::PassthroughSelectionError;
use betterlite_router::retry_policy::fallback::first_default_fallback;
use betterlite_router::routing_groups::error::RoutingGroupError;
use betterlite_router::routing_groups::priority::prioritized;
use betterlite_router::strategy_dispatch::groups::RoutingGroups;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;

use betterlite_router_ports::proxy_router::indexes::RouterIndexes;

use crate::proxy_router::router::ProxyRouter;

pub(super) struct Catalog<'router> {
    pub(super) indexes: &'router RouterIndexes,
    pub(super) router: &'router ProxyRouter,
    pub(super) snapshot: &'router DeploymentCatalog,
}

impl Catalog<'_> {
    pub(super) fn groups(
        &self,
        dispatch: &mut StrategyDispatch,
        model: &str,
    ) -> Result<RoutingGroups, PassthroughSelectionError> {
        self.indexes
            .routing_groups
            .dispatch_groups(dispatch, &|_group| None)
            .map_err(|error| {
                if let RoutingGroupError::Strategy(source) = error {
                    return PassthroughSelectionError::Strategy(source);
                }
                tracing::warn!(%error, "invalid pass-through routing groups");
                PassthroughSelectionError::NoDeployment {
                    model: model.to_owned(),
                }
            })
    }
}

impl CandidateView for Catalog<'_> {
    fn routing_group(&self, model: &str, team_id: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        let group = self.indexes.routing_groups.callable_group(model)?;
        // Listing a group rewrites its rows and removes access_groups. Selection needs the original metadata.
        let mut candidates = Vec::new();
        for member in &group.models {
            let rows = all_deployments(self.snapshot, member, team_id);
            candidates.extend(rows.iter().map(|row| prioritized(group, row)));
        }
        Some(candidates)
    }

    // The Vertex lookup passes only the URL's model, without a caller or reservation context.
    fn filter_access_groups(
        &self,
        _model: &str,
        deployments: Vec<DeploymentSpec>,
        _team_id: Option<&str>,
    ) -> Vec<DeploymentSpec> {
        deployments
    }

    fn filter_reserved(
        &self,
        deployments: Vec<DeploymentSpec>,
        _team_id: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        Ok(deployments)
    }

    fn default_fallback(&self) -> Option<String> {
        first_default_fallback(&self.router.settings.fallbacks)
            .map(|target| target_model_group(target).to_owned())
    }

    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.router.inferred)(model)
    }
}
