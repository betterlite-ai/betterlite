use rand::Rng;
use std::collections::BTreeMap;

use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::deployment_filters::get_order_filtered_deployments;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::access_windows::reservation::reserved_deployments;
use betterlite_router::access_windows::team::filter_team_based_models;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::scope::all_deployments;
use betterlite_router::deployment_catalog::types::{
    Authority, CandidateView, Candidates, CatalogMatch, LookupRequest,
};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::targets::target_model_group;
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
use jiff::tz::TimeZoneDatabase;

use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::pre_call::route_type::RouteType;

use super::deployment::merge_deployment;
use crate::api::vector_search_routes::processing::{Call, Failure, resolve_timeout};
use betterlite_auth::auth_errors::request_state::ReceivedClock;

struct View<'catalog> {
    catalog: &'catalog DeploymentCatalog,
    zones: &'catalog TimeZoneDatabase,
    default: Option<&'catalog str>,
    router: &'catalog ProxyRouter,
    model: &'catalog str,
    clock: &'catalog dyn ReceivedClock,
    grants: KeyGrants,
    enable_pre_call_checks: bool,
}

impl CandidateView for View<'_> {
    fn routing_group(&self, model: &str, team_id: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        let group = self.router.routing_groups.callable_group(model)?;
        let mut members = Vec::new();
        for name in &group.models {
            for mut row in all_deployments(self.catalog, name, team_id) {
                row.model_name.clone_from(name);
                members.push(prioritized(group, &row));
            }
        }
        Some(members)
    }

    #[rustfmt::skip]
    fn filter_access_groups(&self, model: &str, deployments: Vec<DeploymentSpec>, team_id: Option<&str>) -> Vec<DeploymentSpec> {
        let request = AccessFilterRequest {
            model, deployments: &deployments, metadata: Some(&self.grants), litellm_metadata: None, team_id,
        };
        filter_by_access_groups(&request, &self.router.access_groups, &self.router.catalog_queries(self.catalog).lookup).unwrap_or_else(|error| {
            tracing::warn!(%error, "invalid vector model access groups");
            Vec::new()
        })
    }

    fn filter_reserved(
        &self,
        deployments: Vec<DeploymentSpec>,
        team_id: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        reserved_deployments(
            self.model,
            &deployments,
            team_id,
            self.clock.now(),
            self.zones,
        )
    }

    fn default_fallback(&self) -> Option<String> {
        self.default.map(str::to_owned)
    }

    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.router.inferred)(model)
    }
}

#[rustfmt::skip]
fn lookup(view: &View<'_>, authority: Authority<'_>) -> Result<CatalogMatch, CatalogLookupError> {
    let resolver = CatalogResolver {
        catalog: view.catalog, model_group_alias: &view.router.model_group_aliases().into_iter().collect(),
        model_alias_map: &BTreeMap::new(), view,
    };
    resolver.resolve(&LookupRequest { model: view.model, specific_deployment: false, authority })
}

#[rustfmt::skip]
fn candidates(view: &View<'_>, authority: Authority<'_>, found: CatalogMatch) -> Result<Vec<DeploymentSpec>, ProviderFailure> {
    let model = view.model;
    let invalid = |error: CatalogLookupError| ProviderFailure::status(400, error.to_string());
    let rows = match found.candidates {
        Candidates::Single(row) if authority.proxy_admin => return Ok(vec![*row]),
        Candidates::Single(row) => {
            let selected = view.filter_access_groups(&found.group, vec![*row], authority.team_id);
            return filter_team_based_models(selected, authority, model).map_err(invalid);
        }
        // Enforce grants here too because team and wildcard matches can bypass the resolver's named-pool filter.
        Candidates::Pool(pool) => view.filter_access_groups(&found.group, pool, authority.team_id),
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
pub(in crate::api::vector_search_routes::processing) fn team_default(
    router: &ProxyRouter, caller: &KeyModelFields, data: &mut Object,
) -> Result<(), ProviderFailure> {
    let team_id = caller.team_id.as_deref().filter(|team| !team.is_empty());
    let overrides = ["api_key", "api_base", "user_config", "router_settings_override"];
    if data.get("model").and_then(JsonValue::as_str).is_none()
        && let Some(team) = team_id
        && !overrides.iter().any(|field| data.contains_key(*field))
        && let Some(mapped) = router.catalog_queries(&router.catalog_snapshot()).map_team_model(None, team)
            .map_err(|error| ProviderFailure::status(400, error.to_string()))?
    {
        data.insert("model".to_owned(), JsonValue::String(mapped));
    }
    Ok(())
}

#[rustfmt::skip]
pub(in crate::api::vector_search_routes::processing) fn route_model<R: Rng>(
    call: &Call<'_>, data: &mut Object, route: RouteType, random: &mut R,
) -> Result<(), Failure> {
    let state = call.state;
    let caller = &call.caller;
    let Some(model) = data.get("model").and_then(JsonValue::as_str).filter(|name| !name.is_empty()) else { return Ok(()); };
    let router = call.router;
    let snapshot = router.catalog_snapshot();
    let team_id = caller.team_id.as_deref().filter(|team| !team.is_empty());
    let authority = Authority { team_id, proxy_admin: team_id.is_none() && auth_is_proxy_admin(call.key) };
    let view = View {
        catalog: &snapshot, zones: &state.zones, router, model, clock: state.server.virtual_key_auth.clock.as_ref(),
        // Successors may use only the target that passed the engine's budget and access checks.
        default: if data.contains_key("fallback_depth") { None } else { first_default_fallback(&router.settings.fallbacks).map(target_model_group) },
        grants: KeyGrants { models: model_names(&caller.models), team_models: model_names(&caller.team_models) },
        enable_pre_call_checks: state.server.config.sections.static_eligibility.enable_pre_call_checks,
    };
    let found = lookup(&view, authority).map_err(Failure::Lookup)?;
    let rows = candidates(&view, authority, found).map_err(Failure::Provider)?;
    let (index, row) = choose(model, rows, random).map_err(Failure::Provider)?;
    merge_deployment(router, &row, route, data).map_err(Failure::Provider)?;
    let mocks = &state.server.config.sections.mock_response.deployments;
    if let Some(Some(mock)) = mocks.get(index) {
        let value = serde_json::to_value(mock)
            .map_err(|_error| Failure::Provider(ProviderFailure::status(500, "invalid deployment mock".to_owned())))?;
        data.insert("mock_response".to_owned(), value);
    }
    resolve_timeout(&state.server, data, index, route).map_err(Failure::Provider)
}

#[rustfmt::skip]
fn choose<R: Rng>(model: &str, rows: Vec<DeploymentSpec>, random: &mut R) -> Result<(usize, DeploymentSpec), ProviderFailure> {
    let unknown = || ProviderFailure::deployment(Some(model));
    let pool = weights(&rows).map_err(|_error| unknown())?;
    let picked = pick(&pool, random).map_err(|_error| unknown())?;
    let row = rows.into_iter().nth(picked).ok_or_else(unknown)?;
    let Some(Json::Text(position)) = row.extra.get("config_index") else {
        return Err(unknown());
    };
    let index = position.parse().map_err(|_error| unknown())?;
    Ok((index, row))
}
