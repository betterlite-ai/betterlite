use super::Dependencies;
use super::error::AuthorizationError;
use super::selection::{RequestFacts, Selection, check_passthrough, check_route};
use crate::jwt_db_teams::ResolvedTeam;
use crate::jwt_db_teams::db_fallback::{
    DbFallbackContext, DbFallbackRequest, resolve_db_team_fallback,
};
use crate::jwt_db_teams::membership::validate_header_team;
use crate::jwt_db_teams::settings::DbTeamSettings;
use crate::jwt_db_teams::single::resolve_single_team_fallback;
use crate::jwt_provisioning::objects::Objects;

pub(super) async fn authorize_fallback(
    selected: &mut Selection,
    objects: &mut Objects,
    request: &RequestFacts,
    deps: &Dependencies<'_>,
) -> Result<(), AuthorizationError> {
    let teams: &[String] = objects
        .user
        .as_ref()
        .map_or(&[], |user| user.teams.as_slice());
    if selected.team.team_id.is_none() {
        selected.team = fallback_team(
            selected,
            teams,
            objects.effective_user_id.as_deref(),
            request,
            deps,
        )
        .await?;
        objects.membership.clone_from(&selected.team.membership);
        return check_passthrough(&selected.team, request, deps);
    }
    if let Some(header) = &selected.provisional
        && selected.team.team_id.as_ref() == Some(&header.team_id)
    {
        validate_header_team(&header.team_id, teams, &header.header_value)?;
        check_route(
            request,
            deps,
            AuthorizationError::HeaderRouteDenied {
                header_value: header.header_value.clone(),
                route: request.route.clone(),
            },
        )?;
    }
    Ok(())
}

async fn fallback_team(
    selected: &Selection,
    teams: &[String],
    user_id: Option<&str>,
    request: &RequestFacts,
    deps: &Dependencies<'_>,
) -> Result<ResolvedTeam, AuthorizationError> {
    if selected.db_fallback {
        database_fallback(teams, user_id, request, deps, selected.upsert).await
    } else {
        Ok(resolve_single_team_fallback(
            teams,
            user_id,
            Some(selected.upsert),
            deps.candidates.lookup,
            deps.memberships,
        )
        .await?)
    }
}

async fn database_fallback(
    teams: &[String],
    user_id: Option<&str>,
    request: &RequestFacts,
    deps: &Dependencies<'_>,
    upsert: bool,
) -> Result<ResolvedTeam, AuthorizationError> {
    let policy = DbTeamSettings::from_fields(&deps.settings.teams, &deps.settings.routes);
    let query = DbFallbackRequest {
        user_teams: teams,
        user_id,
        requested_model: request.requested_model.as_deref(),
        route: &request.route,
        request_method: request.method.as_deref(),
        team_id_upsert: upsert,
        enforce_model_access: deps.settings.scopes.team_model_access,
    };
    let context = DbFallbackContext {
        lookup: deps.candidates.lookup,
        memberships: deps.memberships,
        models: deps.candidates.models,
        registry: deps.candidates.registry,
        settings: &policy,
    };
    Ok(resolve_db_team_fallback(&query, &context).await?)
}
