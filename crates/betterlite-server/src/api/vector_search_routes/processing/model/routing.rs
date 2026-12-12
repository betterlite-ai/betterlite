use std::collections::BTreeMap;
use std::sync::PoisonError;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::deployment_filters::get_order_filtered_deployments;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::access_windows::reservation::reserved_deployments;
use betterlite_router::access_windows::team::filter_team_based_models;
use betterlite_router::catalog_queries::CatalogQueries;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::scope::all_deployments;
use betterlite_router::deployment_catalog::types::{
    Authority, CandidateView, Candidates, LookupRequest,
};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_group_usage::access_filter::{
    AccessFilterRequest, KeyGrants, filter_by_access_groups,
};
use betterlite_router::retry_policy::fallback::first_default_fallback;
use betterlite_router::router_core::candidates::{deployment_ids, weights};
use betterlite_router::router_core::no_deployment::NoDeployment;
use betterlite_router::routing_groups::priority::prioritized;
use betterlite_router::simple_shuffle::pick;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_listing::access::{KeyModelFields, model_names};
use chrono::{DateTime, Utc};
use jiff::tz::db;

use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::vector_search_routes::Routes;
use crate::api::vector_search_routes::registry::epoch_seconds;
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;

use super::deployment::merge_deployment;
use crate::api::vector_search_routes::processing::resolve_timeout;

struct View<'catalog> {
    queries: CatalogQueries<'catalog>,
    router: &'catalog ProxyRouter,
    model: &'catalog str,
    now: DateTime<Utc>,
    grants: KeyGrants,
    enable_pre_call_checks: bool,
}

impl CandidateView for View<'_> {
    fn routing_group(&self, model: &str, team_id: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        let lookup = &self.queries.lookup;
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

    #[rustfmt::skip]
    fn filter_access_groups(&self, model: &str, deployments: Vec<DeploymentSpec>, team_id: Option<&str>) -> Vec<DeploymentSpec> {
        let request = AccessFilterRequest {
            model, deployments: &deployments, metadata: Some(&self.grants), litellm_metadata: None, team_id,
        };
        filter_by_access_groups(&request, self.queries.access_groups, &self.queries.lookup).unwrap_or_else(|error| {
            tracing::warn!(%error, "invalid vector model access groups");
            Vec::new()
        })
    }

    fn filter_reserved(
        &self,
        deployments: Vec<DeploymentSpec>,
        team_id: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        reserved_deployments(self.model, &deployments, team_id, self.now, db())
    }

    fn default_fallback(&self) -> Option<String> {
        match first_default_fallback(&self.router.settings.fallbacks)? {
            FallbackTarget::Model(name) => Some(name.clone()),
            FallbackTarget::Parameters(target) => Some(target.model.clone()),
        }
    }

    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.queries.lookup.inferred_provider)(model)
    }
}

#[rustfmt::skip]
fn candidates(view: &View<'_>, authority: Authority<'_>) -> Result<Vec<DeploymentSpec>, ProviderFailure> {
    let model = view.model;
    let resolver = CatalogResolver {
        catalog: view.queries.lookup.catalog,
        model_group_alias: &view.router.model_group_aliases().into_iter().collect(),
        model_alias_map: &BTreeMap::new(),
        view,
    };
    let invalid = |error: CatalogLookupError| ProviderFailure::status(400, error.to_string());
    let lookup = LookupRequest { model, specific_deployment: false, authority };
    let found = resolver.resolve(&lookup).map_err(invalid)?;
    let rows = match found.candidates {
        Candidates::Single(row) if authority.proxy_admin => return Ok(vec![*row]),
        Candidates::Single(row) => {
            let selected = view.filter_access_groups(&found.group, vec![*row], authority.team_id);
            return filter_team_based_models(selected, authority, model).map_err(invalid);
        }
        // Early team and wildcard matches bypass the resolver's named-pool filter.
        Candidates::Pool(pool) if !resolver.catalog.model_names.contains(&found.group) => {
            view.filter_access_groups(&found.group, pool, authority.team_id)
        }
        Candidates::Pool(pool) => pool,
    };
    let ids = deployment_ids(&rows);
    let eligible = filter_team_based_models(rows, authority, model).map_err(invalid)?;
    if eligible.is_empty() {
        let error = NoDeployment::new(found.group, 0.0, view.enable_pre_call_checks, Vec::new(), ids);
        return Err(ProviderFailure::status(429, error.message));
    }
    Ok(get_order_filtered_deployments(eligible, None))
}

#[rustfmt::skip]
pub(in crate::api::vector_search_routes::processing) fn route_model(
    state: &Routes, key: &UserAPIKeyAuth, data: &mut Object, route: RouteType,
) -> Result<(), ProviderFailure> {
    let requested = data.get("model").and_then(JsonValue::as_str);
    let unknown = || ProviderFailure::deployment(requested);
    let router = state.catalog.as_deref().ok_or_else(unknown)?;
    let snapshot = router.catalog_snapshot();
    let queries = router.catalog_queries(&snapshot);
    let caller = KeyModelFields::from_key(key).map_err(|_error| unknown())?;
    let team_id = caller.team_id.as_deref().filter(|team| !team.is_empty());
    let overrides = ["api_key", "api_base", "user_config", "router_settings_override"];
    let mut mapped = None;
    if requested.is_none() && let Some(team) = team_id
        && !overrides.iter().any(|field| data.contains_key(*field))
    {
        mapped = queries.map_team_model(None, team)
            .map_err(|error| ProviderFailure::status(400, error.to_string()))?;
    }
    let Some(model) = requested.or(mapped.as_deref()).filter(|name| !name.is_empty()) else {
        return Ok(());
    };
    let authority = Authority { team_id, proxy_admin: team_id.is_none() && auth_is_proxy_admin(key) };
    let view = View {
        queries, router, model, now: epoch_seconds((state.server.executor.clock)()),
        grants: KeyGrants { models: model_names(&caller.models), team_models: model_names(&caller.team_models) },
        enable_pre_call_checks: state.server.config.sections.static_eligibility.enable_pre_call_checks,
    };
    let rows = candidates(&view, authority)?;
    let (index, row) = choose(&state.server, model, rows)?;
    merge_deployment(router, &row, route, data)?;
    let mocks = &state.server.config.sections.mock_response.deployments;
    if let Some(Some(mock)) = mocks.get(index) {
        let value = serde_json::to_value(mock)
            .map_err(|_error| ProviderFailure::status(500, "invalid deployment mock".to_owned()))?;
        data.insert("mock_response".to_owned(), value);
    }
    resolve_timeout(&state.server, data, index, route)
}

fn choose(
    server: &ServerState,
    model: &str,
    rows: Vec<DeploymentSpec>,
) -> Result<(usize, DeploymentSpec), ProviderFailure> {
    let unknown = || ProviderFailure::deployment(Some(model));
    let pool = weights(&rows).map_err(|_error| unknown())?;
    let picked = {
        let mut random = server
            .executor
            .random
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        pick(&pool, &mut *random).map_err(|_error| unknown())?
    };
    let row = rows.into_iter().nth(picked).ok_or_else(unknown)?;
    let Some(Json::Number(position)) = row.extra.get("config_index") else {
        return Err(unknown());
    };
    let index = position
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(unknown)?;
    Ok((index, row))
}
