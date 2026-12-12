use std::collections::BTreeMap;
use std::sync::PoisonError;

use betterlite_auth::auth_model_grants::fallback::is_model_authorized_for_token;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::entity_model_access::resolved::ResolvedDeps;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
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
use betterlite_router::fallback_plans::chains::{ProviderNames, get_fallback_model_group};
use betterlite_router::fallback_plans::plan::{
    DepthOutcome, RequestOverrides, advance_depth, select_chains,
};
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
use jiff::tz::TimeZoneDatabase;

use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::vector_search_routes::Routes;
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;
use crate::state::entity_model_access::content::production_rule;

use super::deployment::merge_deployment;
use crate::api::vector_search_routes::processing::resolve_timeout;

struct View<'catalog> {
    catalog: &'catalog DeploymentCatalog,
    zones: &'catalog TimeZoneDatabase,
    default: Option<&'catalog str>,
    router: &'catalog ProxyRouter,
    model: &'catalog str,
    now: DateTime<Utc>,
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
        reserved_deployments(self.model, &deployments, team_id, self.now, self.zones)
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
async fn authorized(state: &Routes, key: &UserAPIKeyAuth, model: &str) -> bool {
    let Some(catalog) = &state.grants else { return true; };
    let server = &state.server;
    let Ok(rule) = production_rule(server, key, &server.auth_key_lookup.tasks, Some(catalog)) else { return false; };
    let Some(provider) = rule.provider.as_deref() else { return false; };
    let context = ModelAccessContext {
        view: rule.view.as_deref(), provider, global_model_aliases: &rule.global_model_aliases,
        compaction: None, max_recurse_depth: server.auth_model_patterns.max_recurse_depth,
    };
    let admission = rule.member_checks.admission(&context);
    let deps = ResolvedDeps {
        teams: rule.teams.as_deref(), projects: rule.projects.as_deref(), admission: Some(&admission), now: (rule.now)(),
    };
    Box::pin(is_model_authorized_for_token(model, key, &context, &deps)).await
}

#[rustfmt::skip]
async fn select<'request>(state: &'request Routes, key: &UserAPIKeyAuth, mut view: View<'request>, authority: Authority<'_>, fallback: Option<&mut Object>) -> Result<Vec<DeploymentSpec>, ProviderFailure> {
    let error = match lookup(&view, authority) {
        Ok(found) => return candidates(&view, authority, found),
        Err(error) => error,
    };
    let plans = select_chains(&state.server.config.sections.fallback_plans, &RequestOverrides::default());
    if let Some(params) = fallback && matches!(error, CatalogLookupError::Reserved { .. })
        && matches!(advance_depth(plans.budget), DepthOutcome::Continue { .. })
    {
        let context = view.router.lookup.resolution();
        let names = ProviderNames {
            catalog: context.catalog, known_model_names: context.known_model_names, custom_providers: context.custom_providers,
            registry: &context.registry, environment: context.environment,
        };
        let chain = get_fallback_model_group(plans.ordinary, view.model, &names);
        view.default = None;
        for target in chain.into_iter().flat_map(|group| group.targets) {
            view.model = target_model_group(target);
            if !authorized(state, key, view.model).await { continue; }
            let Ok(found) = lookup(&view, authority) else { continue; };
            let Ok(rows) = candidates(&view, authority, found) else { continue; };
            if rows.is_empty() { continue; }
            if let FallbackTarget::Parameters(options) = target {
                params.extend(options.parameters.clone());
            }
            return Ok(rows);
        }
    }
    Err(ProviderFailure::status(400, error.to_string()))
}

#[rustfmt::skip]
pub(in crate::api::vector_search_routes::processing) async fn route_model(
    state: &Routes, key: &UserAPIKeyAuth, data: &mut Object, route: RouteType,
) -> Result<(), ProviderFailure> {
    let requested = data.get("model").and_then(JsonValue::as_str);
    let unknown = || ProviderFailure::deployment(requested);
    let router = state.catalog.as_deref().ok_or_else(unknown)?;
    let snapshot = router.catalog_snapshot();
    let caller = KeyModelFields::from_key(key).map_err(|_error| unknown())?;
    let team_id = caller.team_id.as_deref().filter(|team| !team.is_empty());
    let overrides = ["api_key", "api_base", "user_config", "router_settings_override"];
    let mapped = if requested.is_none()
        && let Some(team) = team_id
        && !overrides.iter().any(|field| data.contains_key(*field))
    {
        router.catalog_queries(&snapshot).map_team_model(None, team)
            .map_err(|error| ProviderFailure::status(400, error.to_string()))?
    } else { None };
    let Some(model) = requested.or(mapped.as_deref()).filter(|name| !name.is_empty()) else { return Ok(()); };
    let authority = Authority { team_id, proxy_admin: team_id.is_none() && auth_is_proxy_admin(key) };
    let view = View {
        catalog: &snapshot, zones: &state.zones, router, model, now: state.server.virtual_key_auth.clock.now(),
        default: first_default_fallback(&router.settings.fallbacks).map(target_model_group),
        grants: KeyGrants { models: model_names(&caller.models), team_models: model_names(&caller.team_models) },
        enable_pre_call_checks: state.server.config.sections.static_eligibility.enable_pre_call_checks,
    };
    let fallback = route == RouteType::VectorStoreSearch && data.get("disable_fallbacks").and_then(JsonValue::as_bool) != Some(true);
    let mut params = Object::new();
    let rows = Box::pin(select(state, key, view, authority, fallback.then_some(&mut params))).await?;
    let (index, row) = choose(&state.server, model, rows)?;
    data.extend(params);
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
    let random = &server.executor.random;
    let picked = pick(
        &pool,
        &mut *random.lock().unwrap_or_else(PoisonError::into_inner),
    )
    .map_err(|_error| unknown())?;
    let row = rows.into_iter().nth(picked).ok_or_else(unknown)?;
    let Some(Json::Text(position)) = row.extra.get("config_index") else {
        return Err(unknown());
    };
    let index = position.parse().map_err(|_error| unknown())?;
    Ok((index, row))
}
