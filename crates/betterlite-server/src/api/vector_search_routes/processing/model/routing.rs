use std::collections::BTreeMap;
use std::ptr;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::access_windows::team::filter_team_based_models;
use betterlite_router::catalog_queries::CatalogQueries;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::scope::all_deployments;
use betterlite_router::deployment_catalog::types::{Authority, CandidateView, LookupRequest};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_group_usage::access_filter::{
    AccessFilterRequest, KeyGrants, filter_by_access_groups,
};
use betterlite_router::routing_groups::priority::prioritized;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_listing::access::{KeyModelFields, model_names};

use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::vector_search_routes::Routes;
use crate::pre_call::route_type::RouteType;
use crate::routing::simple_shuffle::pick_matching;
use crate::state::ServerState;

use super::deployment::merge_deployment;

struct View<'catalog>(CatalogQueries<'catalog>);

impl CandidateView for View<'_> {
    fn routing_group(&self, model: &str, team_id: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        let lookup = &self.0.lookup;
        let group = lookup.routing_groups.callable_group(model)?;
        Some(
            group
                .models
                .iter()
                .flat_map(|name| all_deployments(lookup.catalog, name, team_id))
                .map(|row| prioritized(group, &row))
                .collect(),
        )
    }

    // Screen every result together below, including wildcard and deployment ID matches.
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
        (self.0.lookup.inferred_provider)(model)
    }
}

fn candidates(
    router: &ProxyRouter,
    key: &UserAPIKeyAuth,
    model: &str,
) -> Result<Vec<DeploymentSpec>, ProviderFailure> {
    let snapshot = router.catalog_snapshot();
    let view = View(router.catalog_queries(&snapshot));
    let caller =
        KeyModelFields::from_key(key).map_err(|_error| ProviderFailure::deployment(Some(model)))?;
    let team_id = caller.team_id.as_deref().filter(|team| !team.is_empty());
    let authority = Authority {
        team_id,
        proxy_admin: team_id.is_none() && auth_is_proxy_admin(key),
    };
    let resolver = CatalogResolver {
        catalog: &snapshot,
        model_group_alias: &router.model_group_aliases().into_iter().collect(),
        model_alias_map: &BTreeMap::new(),
        view: &view,
    };
    let invalid = |error: CatalogLookupError| ProviderFailure::status(400, error.to_string());
    let found = resolver
        .resolve(&LookupRequest {
            model,
            specific_deployment: false,
            authority,
        })
        .map_err(invalid)?;
    let grants = KeyGrants {
        models: model_names(&caller.models),
        team_models: model_names(&caller.team_models),
    };
    let request = AccessFilterRequest {
        model: &found.group,
        deployments: found.candidates.deployments(),
        metadata: Some(&grants),
        litellm_metadata: None,
        team_id,
    };
    let rows = filter_by_access_groups(&request, view.0.access_groups, &view.0.lookup)
        .map_err(|error| ProviderFailure::status(400, error.to_string()))?;
    filter_team_based_models(rows, authority, model).map_err(invalid)
}

pub(in crate::api::vector_search_routes::processing) fn route_model(
    state: &Routes,
    key: &UserAPIKeyAuth,
    data: &mut Object,
    route: RouteType,
) -> Result<Option<usize>, ProviderFailure> {
    let Some(model) = data
        .get("model")
        .and_then(JsonValue::as_str)
        .filter(|name| !name.is_empty())
    else {
        return Ok(None);
    };
    let router = state
        .catalog
        .as_deref()
        .ok_or_else(|| ProviderFailure::deployment(Some(model)))?;
    let rows = candidates(router, key, model)?;
    let (index, row) = choose(&state.server, model, rows)?;
    merge_deployment(router, &row, route, data);
    let mocks = &state.server.config.sections.mock_response.deployments;
    if let Some(Some(mock)) = mocks.get(index) {
        let value = serde_json::to_value(mock)
            .map_err(|_error| ProviderFailure::status(500, "invalid deployment mock".to_owned()))?;
        data.insert("mock_response".to_owned(), value);
    }
    Ok(Some(index))
}

fn choose(
    server: &ServerState,
    model: &str,
    rows: Vec<DeploymentSpec>,
) -> Result<(usize, DeploymentSpec), ProviderFailure> {
    let executor = &server.executor;
    let unknown = || ProviderFailure::deployment(Some(model));
    let mut matching = Vec::new();
    let mut sources = Vec::new();
    for row in rows {
        let Some(Json::Number(position)) = row.extra.get("config_index") else {
            return Err(unknown());
        };
        let index = position
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(unknown)?;
        let deployment = executor.deployments.get(index).ok_or_else(unknown)?;
        matching.push(deployment);
        sources.push((deployment, index, row));
    }
    let chosen =
        pick_matching(executor, model, &matching, "a vector model").map_err(|_error| unknown())?;
    let (_, index, row) = sources
        .into_iter()
        .find(|(entry, _, _)| ptr::addr_eq(*entry, chosen))
        .ok_or_else(unknown)?;
    Ok((index, row))
}
