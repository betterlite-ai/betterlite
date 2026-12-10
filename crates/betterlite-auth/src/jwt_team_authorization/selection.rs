use super::error::AuthorizationError;
use super::managed;
use super::{AuthorizationInput, Dependencies};
use crate::auth_team_lookup::lookup::{TeamRequest, TeamSource};
use crate::auth_team_lookup::team::get_team_object;
use crate::jwt_claims::claims::JwtClaims;
use crate::jwt_claims::orgs::OrgClaims as _;
use crate::jwt_claims::teams::TeamClaims as _;
use crate::jwt_db_teams::ResolvedTeam;
use crate::jwt_db_teams::route::is_team_route_allowed;
use crate::jwt_db_teams::settings::DbTeamSettings;
use crate::jwt_provisioning::objects::ObjectRequest;
use crate::jwt_team_selection::candidates::{
    CandidateRequest, find_team_with_model_access, team_passthrough_access,
};
use crate::jwt_team_selection::claims_teams::{find_team_in_claims, get_all_team_ids};
use crate::jwt_team_selection::error::TeamSelectionError;
use crate::jwt_team_selection::header::{HeaderTeam, resolve_team_from_header};
use crate::jwt_team_selection::settings::SelectionSettings;
use crate::virtual_key_routes::pass_through::is_protected_pass_through;
use betterlite_config::sections::jwt_settings::Settings;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub struct RequestFacts {
    pub route: String,
    pub method: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub requested_model: Option<String>,
}

pub(super) struct Selection {
    pub team: ResolvedTeam,
    pub provisional: Option<HeaderTeam>,
    pub header: Option<HeaderTeam>,
    pub db_fallback: bool,
    pub upsert: bool,
}
impl Selection {
    pub(super) fn object_request(
        &self,
        input: &AuthorizationInput,
        claims: &JwtClaims<'_>,
        provisioning: Option<bool>,
    ) -> Result<ObjectRequest, AuthorizationError> {
        let mut request = input.identity.clone();
        request.team_id.clone_from(&self.team.team_id);
        request.org_alias = claims.org_alias(None)?;
        request.user_id_upsert = Some(provisioning.unwrap_or(false));
        Ok(request)
    }
}

pub(super) async fn select(
    input: &AuthorizationInput,
    request: &RequestFacts,
    claims: &JwtClaims<'_>,
    deps: &Dependencies<'_>,
) -> Result<Selection, AuthorizationError> {
    let (mut selected, candidates) = prepare(input, request, claims, deps).await?;
    initial_team(&mut selected, claims, deps).await?;
    candidate_team(
        &mut selected.team,
        &candidates,
        request,
        deps,
        selected.upsert,
    )
    .await?;
    managed::select(&mut selected, input, claims, request, deps).await?;
    check_passthrough(&selected.team, request, deps)?;
    Ok(selected)
}

async fn prepare(
    input: &AuthorizationInput,
    request: &RequestFacts,
    claims: &JwtClaims<'_>,
    deps: &Dependencies<'_>,
) -> Result<(Selection, BTreeSet<String>), AuthorizationError> {
    let mut candidates = get_all_team_ids(claims)?;
    let specific = claims.team_id(None)?;
    let db_fallback = deps.settings.routing.fallback_to_db_teams
        && claims.all_team_ids()?.is_empty()
        && claims.team_alias(None)?.is_none()
        && input.team.team_id.is_none();
    if let Some(team_id) = specific
        && !db_fallback
    {
        candidates.insert(team_id);
    }
    let header_fallback =
        deps.settings.routing.fallback_to_db_teams && input.team.team_id.is_none();
    let header = resolve_team_from_header(
        Some(&request.headers),
        &candidates,
        header_fallback,
        deps.candidates.lookup,
    )
    .await?;
    let provisional = header
        .clone()
        .filter(|selected| header_fallback && !candidates.contains(&selected.team_id));
    Ok((
        Selection {
            team: input.team.clone(),
            provisional,
            header,
            db_fallback,
            upsert: input.provisioning.is_some() && deps.settings.teams.team_id_upsert,
        },
        candidates,
    ))
}

impl From<&Settings> for SelectionSettings {
    fn from(settings: &Settings) -> Self {
        Self {
            teams: settings.teams.clone(),
            routes: settings.routes.clone(),
            scopes: settings.scopes.clone(),
            routing: settings.routing.clone(),
        }
    }
}

async fn initial_team(
    selected: &mut Selection,
    claims: &JwtClaims<'_>,
    deps: &Dependencies<'_>,
) -> Result<(), AuthorizationError> {
    if let Some(chosen) = &selected.header {
        selected.team.team_id = Some(chosen.team_id.clone());
        let read = TeamRequest {
            team_id: &chosen.team_id,
            source: TeamSource::CacheThenDatabase,
            team_id_upsert: selected.upsert && selected.provisional.is_none(),
        };
        selected.team.team = Some(match get_team_object(deps.candidates.lookup, read).await {
            Ok(row) => row.team,
            Err(error) if error.http().is_some() && selected.provisional.is_some() => {
                return Err(AuthorizationError::from(
                    TeamSelectionError::HeaderTeamMembershipDenied {
                        header_value: chosen.header_value.clone(),
                    },
                ));
            }
            Err(error) => {
                return Err(AuthorizationError::from(TeamSelectionError::Lookup(
                    Box::new(error),
                )));
            }
        });
    } else if selected.team.team_id.is_none() && !selected.db_fallback {
        let (team_id, team) = find_team_in_claims(
            claims,
            deps.candidates.lookup,
            &SelectionSettings::from(deps.settings),
            Some(selected.upsert),
        )
        .await?;
        selected.team.team_id = team_id;
        selected.team.team = team;
    }
    Ok(())
}

async fn candidate_team(
    team: &mut ResolvedTeam,
    candidates: &BTreeSet<String>,
    request: &RequestFacts,
    deps: &Dependencies<'_>,
    upsert: bool,
) -> Result<(), AuthorizationError> {
    if team.team_id.is_none() && team.team.is_none() {
        let query = CandidateRequest {
            team_ids: candidates,
            requested_model: request.requested_model.as_deref(),
            route: &request.route,
            request_method: request.method.as_deref(),
        };
        if let Some((id, row)) = find_team_with_model_access(
            &query,
            &deps.candidates,
            &SelectionSettings::from(deps.settings),
        )
        .await?
        {
            team.team_id = Some(id);
            team.team = Some(row);
        }
    }
    load_passthrough_team(team, request, deps, upsert).await
}

async fn load_passthrough_team(
    team: &mut ResolvedTeam,
    request: &RequestFacts,
    deps: &Dependencies<'_>,
    upsert: bool,
) -> Result<(), AuthorizationError> {
    let method = request.method.as_deref().map(str::to_uppercase);
    if let Some(team_id) = &team.team_id
        && team.team.is_none()
        && is_protected_pass_through(&request.route, method.as_deref(), deps.candidates.registry)
    {
        let query = TeamRequest {
            team_id,
            source: TeamSource::CacheThenDatabase,
            team_id_upsert: upsert,
        };
        team.team = Some(
            get_team_object(deps.candidates.lookup, query)
                .await
                .map_err(|error| TeamSelectionError::Lookup(Box::new(error)))?
                .team,
        );
    }
    Ok(())
}

pub(super) fn check_route(
    request: &RequestFacts,
    deps: &Dependencies<'_>,
    denial: AuthorizationError,
) -> Result<(), AuthorizationError> {
    let policy = DbTeamSettings::from_fields(&deps.settings.teams, &deps.settings.routes);
    if is_team_route_allowed(
        &request.route,
        request.method.as_deref(),
        deps.candidates.registry,
        &policy,
    ) {
        Ok(())
    } else {
        Err(denial)
    }
}

pub(super) fn check_passthrough(
    team: &ResolvedTeam,
    request: &RequestFacts,
    deps: &Dependencies<'_>,
) -> Result<(), AuthorizationError> {
    if team.team_id.is_some()
        && !team_passthrough_access(
            team.team.as_ref(),
            &request.route,
            request.method.as_deref(),
            &deps.settings.routes.team_allowed_routes,
            deps.candidates.registry,
        )
    {
        Err(AuthorizationError::from(
            TeamSelectionError::PassThroughDenied {
                route: request.route.clone(),
            },
        ))
    } else {
        Ok(())
    }
}
