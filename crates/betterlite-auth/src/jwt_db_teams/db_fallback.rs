use std::collections::BTreeMap;

use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::auth_model_patterns::decision::ModelAccessContext;
use crate::auth_request_models::RequestedModels;
use crate::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use crate::auth_team_lookup::team::get_team_object;
use crate::entity_model_access::error::EntityModelAccessError;
use crate::entity_model_access::team::{TeamAccessRequest, can_team_access_model};
use crate::identity_grants::team_grants::team_json_columns;
use crate::membership_load::MembershipLookup;
use crate::pass_through_registry::PassThroughRegistry;

use super::ResolvedTeam;
use super::error::DbTeamsError;
use super::membership::load_membership;
use super::route::is_team_route_allowed;
use super::settings::DbTeamSettings;

// what the DB fallback scans: the user's stored teams in order, the request facts and the upsert switch.
pub struct DbFallbackRequest<'request> {
    pub user_teams: &'request [String],
    pub user_id: Option<&'request str>,
    pub requested_model: Option<&'request str>,
    pub route: &'request str,
    pub request_method: Option<&'request str>,
    pub team_id_upsert: bool,
    pub enforce_team_based_model_access: bool,
}

// the reads a candidate makes: team rows, membership rows, the router-backed model view and the passthrough registry.
pub struct DbFallbackContext<'context> {
    pub lookup: &'context TeamLookup,
    pub memberships: &'context MembershipLookup,
    pub models: &'context ModelAccessContext<'context>,
    pub registry: &'context PassThroughRegistry,
    pub settings: &'context DbTeamSettings,
}

enum Verdict {
    // the row did not load, so it never counts as a resolved membership
    Absent,
    // the row loaded but grants neither the model nor the route
    Skip,
    Selected(Box<LiteLLMTeamTable>),
}

// _resolve_db_team_fallback: the first stored team that loads, grants the model and may call the route.
pub async fn resolve_db_team_fallback(
    request: &DbFallbackRequest<'_>,
    deps: &DbFallbackContext<'_>,
) -> Result<ResolvedTeam, DbTeamsError> {
    let route_allowed = is_team_route_allowed(
        request.route,
        request.request_method,
        deps.registry,
        deps.settings,
    );
    let mut any_team_resolved = false;
    for candidate in request.user_teams {
        match candidate_verdict(candidate, request, deps, route_allowed).await? {
            Verdict::Absent => {}
            Verdict::Skip => any_team_resolved = true,
            Verdict::Selected(team) => return selected(candidate, request, deps, *team).await,
        }
    }
    denied(request, any_team_resolved)
}

async fn candidate_verdict(
    candidate: &str,
    request: &DbFallbackRequest<'_>,
    deps: &DbFallbackContext<'_>,
    route_allowed: bool,
) -> Result<Verdict, DbTeamsError> {
    let team = match get_team_object(
        deps.lookup,
        TeamRequest {
            team_id: candidate,
            source: TeamSource::CacheThenDatabase,
            team_id_upsert: request.team_id_upsert,
        },
    )
    .await
    {
        Ok(team) => team,
        // LiteLLM skips only an HTTPException here; a plain lookup failure escapes
        Err(error) if error.http().is_some() => return Ok(Verdict::Absent),
        Err(error) => return Err(DbTeamsError::Lookup(Box::new(error))),
    };
    // LiteLLM tests the model for truthiness, so an empty value never runs the model check
    if let Some(model) = request.requested_model.filter(|value| !value.is_empty()) {
        match grants_model(model, &team.team, deps).await {
            Ok(()) => {}
            // only the model grant's ProxyException skips a candidate; anything else escapes
            Err(error) if error.denial().is_some() => return Ok(Verdict::Skip),
            Err(error) => return Err(DbTeamsError::ModelAccess(Box::new(error))),
        }
    }
    // the route gate runs after the model check, so a denied route still performed it
    if !route_allowed {
        return Ok(Verdict::Skip);
    }
    Ok(Verdict::Selected(Box::new(team.team)))
}

// the first usable team debug-logs the pick and loads its member row only for a truthy user id
async fn selected(
    candidate: &str,
    request: &DbFallbackRequest<'_>,
    deps: &DbFallbackContext<'_>,
    team: LiteLLMTeamTable,
) -> Result<ResolvedTeam, DbTeamsError> {
    tracing::debug!(
        team_id = candidate.as_str(),
        "JWT DB team fallback: resolved team_id={candidate} from user DB membership"
    );
    let membership = load_membership(request.user_id, candidate, deps.memberships).await?;
    Ok(ResolvedTeam {
        team_id: Some(candidate.to_owned()),
        team: Some(team),
        membership,
    })
}

// can_team_access_model with team_model_aliases(team): an unrequested model never reaches it
async fn grants_model(
    model: &str,
    team: &LiteLLMTeamTable,
    deps: &DbFallbackContext<'_>,
) -> Result<(), EntityModelAccessError> {
    let columns = team_json_columns(team);
    let aliases = columns.model_aliases.unwrap_or_default();
    let key_aliases = BTreeMap::new();
    let grant = TeamAccessRequest {
        team: Some(team),
        team_aliases: &aliases,
        key_aliases: &key_aliases,
        lookup: Some(deps.lookup),
    };
    can_team_access_model(&RequestedModels::One(model.to_owned()), &grant, deps.models).await
}

// no usable candidate: enforcement answers the two 403 shapes, otherwise the empty tuple
fn denied(
    request: &DbFallbackRequest<'_>,
    any_team_resolved: bool,
) -> Result<ResolvedTeam, DbTeamsError> {
    if !request.enforce_team_based_model_access {
        return Ok(ResolvedTeam::default());
    }
    match request.requested_model.filter(|value| !value.is_empty()) {
        // a route-denied candidate still resolved, so the model message wins
        Some(model) if any_team_resolved => Err(DbTeamsError::NoMemberTeamForModel {
            model: model.to_owned(),
        }),
        Some(_) | None => Err(DbTeamsError::NotAMemberOfAnyTeam),
    }
}
