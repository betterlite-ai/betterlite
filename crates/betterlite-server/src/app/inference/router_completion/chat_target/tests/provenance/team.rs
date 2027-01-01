use std::collections::BTreeMap;

use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::{Authority, CandidateView, LookupRequest};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::router_completion::types::Deployment;

pub(super) fn resolve_for_team(proxy: &ProxyRouter, model: &str) -> Deployment {
    let catalog = proxy.catalog_snapshot();
    let resolver = CatalogResolver {
        catalog: &catalog,
        model_group_alias: &BTreeMap::new(),
        model_alias_map: &BTreeMap::new(),
        view: &TeamLookup(proxy),
    };
    let matched = resolver
        .resolve(&LookupRequest {
            model,
            specific_deployment: false,
            authority: Authority {
                team_id: Some("owner"),
                proxy_admin: false,
            },
        })
        .unwrap();
    let [row] = matched.candidates.deployments() else {
        panic!("expected one team row");
    };
    Deployment {
        model_name: row.model_name.clone(),
        model_info: row.model_info.clone(),
        litellm_params: row.litellm_params.clone(),
    }
}

struct TeamLookup<'router>(&'router ProxyRouter);

impl CandidateView for TeamLookup<'_> {
    fn routing_group(&self, _model: &str, _team_id: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        None
    }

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
        None
    }

    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.0.inferred)(model)
    }
}
