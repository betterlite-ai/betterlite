use std::collections::BTreeMap;

use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::auth_pricing::routes::route_skips_budget_checks;
use crate::auth_pricing::unpriced::unpriced_models_in_request;
use crate::auth_request_models::RequestedModels;
use crate::auth_request_models::catalog::Collaborators as ModelCollaborators;
use crate::auth_request_models::model::get_model_from_request;
use crate::auth_request_models::sources::{DispatchContext, RequestSnapshot};
use crate::entity_model_access::groups::key_access_group_grants_model;
use crate::entity_model_access::team::{TeamAccessRequest, can_team_access_model};
use crate::route_match::classifier::is_llm_api_route;
use crate::route_match::templates::RouteValue;
use crate::team_budget_admission::TeamRequest;
use crate::team_budget_admission::error::membership_failure;
use crate::team_budget_admission::member_scope::check_team_member_model_access;
use crate::team_budget_admission::sources::{Membership, MembershipSource};

use super::context::{Collaborators, RequestState, key_aliases, names_model, team_aliases};
use super::denial::{team_model_denial, unpriced_exception};
use super::error::CommonChecksError;

// what the pre-model-access steps resolved and every later step reads
pub struct Preloaded {
    pub model: RequestedModels,
    pub skip_all: bool,
    pub membership: Membership,
    pub membership_loaded: bool,
    pub team_aliases: BTreeMap<String, String>,
    pub key_aliases: BTreeMap<String, String>,
}

// get_model_from_request, the shared membership load, the unpriced refusal, the blocked team and the team grant
pub async fn run(
    request: &mut RequestState<'_>,
    deps: &Collaborators<'_>,
) -> Result<Preloaded, CommonChecksError> {
    let model = resolve_model(request, deps)?;
    let skip_all = request.skip_budget_checks || route_skips_budget_checks(request.route);
    let membership = load_membership(request, deps, &model, skip_all).await?;
    let membership_loaded = matches!(membership, Membership::Loaded(_));
    check_unpriced(request, deps, &model)?;
    check_blocked_team(request.team)?;
    let team_aliases = team_aliases(request.token.as_deref());
    let key_aliases = key_aliases(request.token.as_deref());
    check_team_model(request, deps, &model, &team_aliases, &key_aliases).await?;
    check_member_scope(request, deps, &model, membership.clone()).await?;
    Ok(Preloaded {
        model,
        skip_all,
        membership,
        membership_loaded,
        team_aliases,
        key_aliases,
    })
}

fn resolve_model(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
) -> Result<RequestedModels, CommonChecksError> {
    let snapshot = RequestSnapshot {
        route: request.route,
        body: request.body,
        headers: request.headers,
        query: request.query,
        dispatch: DispatchContext {
            endpoint_marker: request.endpoint_marker,
            path_params: request.path_params,
        },
        team_id: request.team_id,
    };
    let collaborators = ModelCollaborators {
        catalog: Some(deps.resolver.catalog.as_ref()),
        decoders: deps.resolver.decoders.as_ref(),
    };
    get_model_from_request(&snapshot, &collaborators)
        .map_err(|error| CommonChecksError::other(error.to_string()))
}

// get_team_membership runs when the request names a model or budgets are enabled, before any priced read
async fn load_membership(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
    model: &RequestedModels,
    skip_all: bool,
) -> Result<Membership, CommonChecksError> {
    let wanted = names_model(model) || !skip_all;
    let user_id = request
        .token
        .as_deref()
        .and_then(|token| token.view.token.user_id.as_deref())
        .filter(|_| wanted);
    let (Some(team), Some(user)) = (request.team, user_id) else {
        return Ok(Membership::Unloaded);
    };
    let loaded = deps
        .teams
        .memberships
        .team_membership(user, &team.fields.base.team_id)
        .await
        .map_err(|error| CommonChecksError::Failure(membership_failure(&error)))?;
    Ok(Membership::Loaded(loaded.map(Box::new)))
}

fn check_unpriced(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
    model: &RequestedModels,
) -> Result<(), CommonChecksError> {
    if !request.settings.block_unpriced {
        return Ok(());
    }
    if !is_llm_api_route(&RouteValue::Text(request.route)) {
        return Ok(());
    }
    let unpriced = unpriced_models_in_request(model, deps.pricing)
        .map_err(|error| CommonChecksError::other(error.to_string()))?;
    if unpriced.is_empty() {
        return Ok(());
    }
    Err(CommonChecksError::Proxy(Box::new(unpriced_exception(
        &unpriced,
    ))))
}

// the ordinary exception B757 answers with its 401 auth_error
fn check_blocked_team(team: Option<&LiteLLMTeamTable>) -> Result<(), CommonChecksError> {
    let Some(row) = team.filter(|row| row.fields.base.blocked) else {
        return Ok(());
    };
    Err(CommonChecksError::other(format!(
        "Team={} is blocked. Update via `/team/unblock` if you're an admin.",
        row.fields.base.team_id
    )))
}

// can_team_access_model, and only the team_model_access_denied type is retried against the key's access groups
async fn check_team_model(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
    model: &RequestedModels,
    team_alias_map: &BTreeMap<String, String>,
    key_alias_map: &BTreeMap<String, String>,
) -> Result<(), CommonChecksError> {
    if !names_model(model) {
        return Ok(());
    }
    let Some(team) = request.team else {
        return Ok(());
    };
    let access = TeamAccessRequest {
        team: Some(team),
        team_aliases: team_alias_map,
        key_aliases: key_alias_map,
        lookup: deps.team_lookup,
    };
    let error = match can_team_access_model(model, &access, deps.models).await {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    let Some(denial) = team_model_denial(&error) else {
        return Err(CommonChecksError::entity_model(error));
    };
    let granted = key_access_group_grants_model(
        model,
        request.token.as_deref(),
        Some(team),
        deps.team_lookup,
        deps.models,
    )
    .await
    .map_err(|escape| CommonChecksError::entity_model(escape))?;
    if granted {
        return Ok(());
    }
    Err(CommonChecksError::Proxy(Box::new(denial)))
}

// _check_team_member_model_access: a token user with a team and a requested model
async fn check_member_scope(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
    model: &RequestedModels,
    membership: Membership,
) -> Result<(), CommonChecksError> {
    let Some(token) = request.token.as_deref() else {
        return Ok(());
    };
    let some_user = token
        .view
        .token
        .user_id
        .as_deref()
        .is_some_and(|user_id| !user_id.is_empty());
    if !names_model(model) || request.team.is_none() || !some_user {
        return Ok(());
    }
    let team_request = TeamRequest {
        team: request.team,
        token: Some(token),
        user_email: request.user.and_then(|row| row.user_email.as_deref()),
        model,
        membership,
    };
    check_team_member_model_access(deps.teams, &team_request)
        .await
        .map_err(|error| CommonChecksError::team_budget(error))
}

// the joined model names a denial message spells
pub fn requested_text(models: &RequestedModels) -> String {
    match models {
        RequestedModels::None => String::new(),
        RequestedModels::One(name) => name.clone(),
        RequestedModels::Many(names) => names.join(","),
    }
}
