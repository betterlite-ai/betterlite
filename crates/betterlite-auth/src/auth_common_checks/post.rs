use betterlite_config::sections::auth_pricing::MaxBudget;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_models::model_registration::JsonObject;

use crate::auth_key_budgets::money::Money;
use crate::auth_policy_support::guardrails::guardrail_modification_check;
use crate::auth_policy_support::tools::check_tools_allowlist;
use crate::auth_pricing::request::{
    RequestFacts, enforce_user_param_check, global_proxy_budget_check,
};
use crate::organization_route_policy::membership::{OrganizationMembership, RouteUser};
use crate::organization_route_policy::role_check::check_organization_role;
use crate::organization_route_policy::team_context::add_team_org_context;

use super::context::{CatchingTeamOrganization, Collaborators, RequestState, RouteRequest};
use super::error::CommonChecksError;
use super::pre::Preloaded;

// the checks after the budget batch, each of which stops every later step
pub async fn run(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
    pre: &Preloaded,
) -> Result<(), CommonChecksError> {
    let facts = RequestFacts {
        method: request.method,
        route: request.route,
        body: request.body,
    };
    enforce_user_param_check(request.pricing_settings.enforce_user_param, &facts)
        .map_err(|error| CommonChecksError::other(error.to_string()))?;
    if let Some(denial) = global_proxy_budget_check(
        max_budget(request.pricing_settings.max_budget),
        request.global_spend,
        pre.skip_all,
        request.route,
    ) {
        return Err(CommonChecksError::denial(&denial));
    }
    guardrail_modification_check(request.body, request.team)
        .map_err(|error| CommonChecksError::Failure(error.into_auth_failure()))?;
    let caller = request.user.map(route_user);
    check_organization_role(caller.as_ref(), request.route, request.body)
        .map_err(|error| CommonChecksError::Proxy(Box::new(error.into_proxy_exception())))?;
    let enriched = enriched_body(request, deps).await?;
    check_route(request, deps, &enriched)?;
    if let Some(resources) = deps.resources {
        resources
            .check_vector_stores(request.body, request.token.as_deref(), request.team)
            .await
            .map_err(CommonChecksError::vector)?;
    }
    if let Some(extractors) = deps.tools {
        check_tools_allowlist(
            request.body,
            request.token.as_deref(),
            request.team,
            request.route,
            extractors,
        )
        .map_err(|error| CommonChecksError::Proxy(Box::new(error.into_proxy_exception())))?;
    }
    Ok(())
}

const fn max_budget(configured: MaxBudget) -> Money {
    match configured {
        MaxBudget::Finite(value) => Money::Finite(value),
        MaxBudget::Nan => Money::Nan,
        MaxBudget::PositiveInfinity => Money::PositiveInfinity,
        MaxBudget::NegativeInfinity => Money::NegativeInfinity,
    }
}

// the organization RBAC row lists only the two fields the route matrix reads
fn route_user(row: &LiteLLMUserTable) -> RouteUser {
    RouteUser {
        user_role: row.user_role.clone(),
        organization_memberships: row.organization_memberships.as_ref().map(|rows| {
            rows.iter()
                .map(|membership| OrganizationMembership {
                    organization_id: Some(membership.organization_id.clone()),
                    user_role: membership.user_role.clone(),
                })
                .collect()
        }),
    }
}

// add_team_org_context_to_request_body: B737's HTTPException becomes a missing organization, nothing else is caught
async fn enriched_body(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
) -> Result<JsonObject, CommonChecksError> {
    let Some(port) = deps.team_org else {
        return Ok(request.body.clone());
    };
    add_team_org_context(
        request.route,
        request.body,
        &CatchingTeamOrganization { port },
        deps.route_template,
    )
    .await
    .map_err(|failure| CommonChecksError::other(failure.to_string()))
}

// the route gate enforces by raising; its boolean answer is not part of the contract
fn check_route(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
    body: &JsonObject,
) -> Result<(), CommonChecksError> {
    let route_request = RouteRequest {
        route: request.route,
        method: request.method,
        user_id_query: deps.user_id_query,
        body,
        token: request.token.as_deref(),
        user: request.user,
        registry: deps.route_registry,
        admin_only_routes: deps.admin_only_routes,
        team_allowed_routes: deps.team_allowed_routes,
    };
    deps.route_gate
        .check(&route_request)
        .map_err(CommonChecksError::Proxy)?;
    Ok(())
}
