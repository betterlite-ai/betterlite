use betterlite_auth::auth_org_lookup::error::OrgLookupError;
use betterlite_auth::auth_org_lookup::organization::{OrgId, OrgLookup, get_org_object};
use betterlite_auth::auth_org_lookup::project::get_project_object;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::member_router_writes::body::{
    CONFIG_FIELD, DEFAULT_MODEL_FIELD, object, text,
};
use betterlite_server_management::member_router_writes::caller::MemberRouterCaller;
use betterlite_server_management::member_router_writes::config::validate_member_config;
use betterlite_server_management::member_router_writes::dependencies::{
    MemberRouterServices, authorize_router_dependencies,
};
use betterlite_server_management::member_router_writes::error::MemberRouterError;

pub mod error;
#[cfg(any(test, feature = "testing"))]
#[path = "auto_router_access/fixtures/mod.rs"]
pub mod fixtures;
mod loads;
mod request;

use self::error::AutoRouterAccessError;
use self::loads::{AutoRouterObjects, with_loaded_objects};

// the collaborators auto_router_checks.py reaches through the proxy: the team, membership and object
// lookups, plus B378's dependency services, whose object port this entry replaces with loaded rows
pub struct AutoRouterServices<'service> {
    pub teams: &'service TeamLookup,
    pub memberships: &'service MembershipLookup,
    pub organizations: &'service OrgLookup,
    pub dependencies: &'service MemberRouterServices<'service>,
    pub now: f64,
}

fn is_member(team: &LiteLLMTeamTable, user_id: &str) -> bool {
    team.fields
        .base
        .members_with_roles
        .iter()
        .any(|member| member.base.user_id.as_deref() == Some(user_id))
}

// the actor and team the router names: one 403 for a caller that is not an authenticated team
fn check_identity<'input>(
    model_info: &'input JsonObject,
    request_kwargs: &JsonObject,
) -> Result<(&'input str, MemberRouterCaller), AutoRouterAccessError> {
    let caller =
        request::caller_of(request_kwargs).ok_or(AutoRouterAccessError::MissingIdentity)?;
    let team_id = text(model_info.get("team_id"))
        .filter(|team_id| !team_id.is_empty())
        .ok_or(AutoRouterAccessError::MissingIdentity)?;
    if caller.team_id.as_deref() != Some(team_id) && caller.user_role != Some(UserRole::ProxyAdmin)
    {
        return Err(AutoRouterAccessError::ForeignTeam);
    }
    Ok((team_id, caller))
}

async fn load_team(
    team_id: &str,
    services: &AutoRouterServices<'_>,
) -> Result<LiteLLMTeamTable, AutoRouterAccessError> {
    if services.teams.database.is_none() {
        return Err(AutoRouterAccessError::DatabaseUnavailable);
    }
    let request = TeamRequest {
        team_id,
        source: TeamSource::CacheThenDatabase,
        team_id_upsert: false,
    };
    match get_team_object(services.teams, request).await {
        Ok(team) => Ok(team.team),
        Err(TeamLookupError::TeamNotFound { .. }) => Err(AutoRouterAccessError::TeamGone),
        Err(error) => Err(AutoRouterAccessError::Team(error)),
    }
}

fn check_membership(
    caller: &MemberRouterCaller,
    team: &LiteLLMTeamTable,
) -> Result<(), AutoRouterAccessError> {
    let revoked = caller.user_role != Some(UserRole::ProxyAdmin)
        && caller
            .user_id
            .as_deref()
            .is_some_and(|user_id| user_id.is_empty() || !is_member(team, user_id));
    if revoked {
        return Err(AutoRouterAccessError::MembershipRevoked);
    }
    Ok(())
}

// blocked first, then the config object and its validation, before any membership or object read
fn load_config<'deployment>(
    deployment: &'deployment JsonObject,
    team: &LiteLLMTeamTable,
) -> Result<(JsonObject, Option<&'deployment str>), AutoRouterAccessError> {
    if team.fields.base.blocked {
        return Err(AutoRouterAccessError::Member(
            MemberRouterError::TeamBlocked,
        ));
    }
    let Some(params) = object(deployment.get("litellm_params")) else {
        return Err(AutoRouterAccessError::InvalidConfiguration);
    };
    let Some(raw_config) = object(params.get(CONFIG_FIELD)) else {
        return Err(AutoRouterAccessError::InvalidConfiguration);
    };
    let default_model = text(params.get(DEFAULT_MODEL_FIELD));
    let config = validate_member_config(raw_config).map_err(AutoRouterAccessError::Member)?;
    Ok((config, default_model))
}

async fn load_organization(
    team: &LiteLLMTeamTable,
    services: &AutoRouterServices<'_>,
) -> Result<Option<OrganizationTable>, AutoRouterAccessError> {
    let Some(organization_id) = team.fields.base.organization_id.as_deref() else {
        return Ok(None);
    };
    match get_org_object(
        services.organizations,
        OrgId::Text(organization_id.to_owned()),
        false,
    )
    .await
    {
        Ok(organization) => Ok(organization),
        Err(OrgLookupError::NotFound { .. }) => Err(AutoRouterAccessError::Member(
            MemberRouterError::OrganizationUnavailable,
        )),
        Err(error) => Err(AutoRouterAccessError::OrganizationRead(error)),
    }
}

async fn load_project(
    caller: &MemberRouterCaller,
    services: &AutoRouterServices<'_>,
) -> Result<Option<ProjectTable>, AutoRouterAccessError> {
    let Some(project_id) = caller.project_id.as_deref() else {
        return Ok(None);
    };
    let cached = get_project_object(services.organizations, project_id, services.now)
        .await
        .map_err(AutoRouterAccessError::ProjectRead)?;
    Ok(cached.map(|row| row.project))
}

// the membership row, then the organization and the project the dependency check judges
async fn load_objects(
    caller: &MemberRouterCaller,
    team: &LiteLLMTeamTable,
    team_id: &str,
    services: &AutoRouterServices<'_>,
) -> Result<AutoRouterObjects, AutoRouterAccessError> {
    let membership = match caller.user_id.as_deref() {
        Some(user_id) => services
            .memberships
            .get_team_membership(Some(user_id), Some(team_id))
            .await
            .map_err(AutoRouterAccessError::MembershipRead)?,
        None => None,
    };
    let organization = load_organization(team, services).await?;
    let project = load_project(caller, services).await?;
    Ok(AutoRouterObjects {
        membership,
        organization,
        project,
    })
}

// authorize_member_auto_router_inference: identity, team, membership, blocked team and config, the
// dependency rows, then B377's dependency checks; a non-router deployment is not this policy's
pub async fn authorize_member_auto_router_inference(
    deployment: Option<&JsonObject>,
    request_kwargs: &JsonObject,
    services: &AutoRouterServices<'_>,
) -> Result<(), AutoRouterAccessError> {
    let Some(deployment) = deployment else {
        return Ok(());
    };
    let Some(model_info) = object(deployment.get("model_info")) else {
        return Ok(());
    };
    if !matches!(model_info.get("member_auto_router"), Some(Json::Bool(true))) {
        return Ok(());
    }
    let (team_id, caller) = check_identity(model_info, request_kwargs)?;
    let team = load_team(team_id, services).await?;
    check_membership(&caller, &team)?;
    let (config, default_model) = load_config(deployment, &team)?;
    let objects = load_objects(&caller, &team, team_id, services).await?;
    let dependencies = with_loaded_objects(services.dependencies, &objects);
    authorize_router_dependencies(&config, default_model, &caller, &team, &dependencies)
        .await
        .map_err(AutoRouterAccessError::Member)
}
