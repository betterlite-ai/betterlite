use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::team_fields::Settings as TeamFieldsSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::team_access::access::TeamRole;
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use serde::Serialize;

use crate::team_fields::rows::GeneralSettingsMap;
use crate::team_request_contracts::update::UpdateTeamRequest;

use super::effects::TeamUpdateEffects;
use super::error::TeamUpdateError;
use super::steps;

pub mod guards;
pub mod write;

#[derive(Clone, Copy)]
pub struct TeamUpdateCaller<'call> {
    pub auth: &'call UserAPIKeyAuth,
    pub principal: &'call Principal,
    pub litellm_changed_by: Option<&'call str>,
}

#[derive(Clone, Copy)]
pub struct TeamUpdateSettings<'settings> {
    pub general: &'settings GeneralSettingsMap,
    pub team_fields: &'settings TeamFieldsSettings,
    pub budget_reset: &'settings BudgetResetSettings,
    pub database_tz: &'settings TimeZoneDatabase,
    pub now: DateTime<Utc>,
}

#[derive(Clone, Copy)]
pub struct TeamUpdateSession<'session> {
    pub caller: TeamUpdateCaller<'session>,
    pub settings: TeamUpdateSettings<'session>,
    pub effects: &'session dyn TeamUpdateEffects,
}

#[derive(Debug, Serialize)]
pub struct TeamUpdateResponse {
    pub team_id: String,
    pub data: LiteLLMTeamTable,
}

pub async fn update_team(
    mut request: UpdateTeamRequest,
    caller: &TeamUpdateCaller<'_>,
    settings: &TeamUpdateSettings<'_>,
    effects: &dyn TeamUpdateEffects,
) -> Result<TeamUpdateResponse, TeamUpdateError> {
    ensure_database(effects)?;
    let clocks = clocks_of(settings);
    validate_submitted(&request, settings, clocks)?;
    let team_caller = TeamCaller::try_from(caller.auth)?;
    let existing = load_team(&request.team_id, &team_caller, effects).await?;
    let role = authorize(&team_caller, &existing, effects).await?;
    request = guards::filter_for_team_admin(request, &existing, role, settings)?;
    guards::check_router_settings(&request, effects).await?;
    guards::check_admin_only_grants(&request, &existing, caller)?;
    steps::check_budget_pair(&request.fields, &existing)?;
    guards::apply_organization_change(&mut request, &existing, &team_caller, effects).await?;
    guards::check_organization_limits(&request, &existing, effects).await?;
    let guard = guards::budget_guard(&request, &existing, role, &team_caller)?;
    let session = TeamUpdateSession {
        caller: *caller,
        settings: *settings,
        effects,
    };
    guards::check_model_budget_authority(&request, &existing, &team_caller, session).await?;
    write::update_after_guards(request, existing, guard, session).await
}

fn ensure_database(effects: &dyn TeamUpdateEffects) -> Result<(), TeamUpdateError> {
    if effects.database_connected() {
        return Ok(());
    }
    Err(TeamUpdateError::http(500, steps::DB_NOT_CONNECTED_ERROR))
}

fn clocks_of(settings: &TeamUpdateSettings<'_>) -> ResetClocks<'_> {
    ResetClocks {
        reset_now: settings.now,
        calendar_now: settings.now,
        calendar_timezone: None,
    }
}

fn validate_submitted(
    request: &UpdateTeamRequest,
    settings: &TeamUpdateSettings<'_>,
    clocks: ResetClocks<'_>,
) -> Result<(), TeamUpdateError> {
    steps::validate_budget_fields(&request.fields)?;
    steps::validate_durations(
        &request.fields,
        settings.budget_reset,
        clocks,
        settings.database_tz,
    )?;
    steps::validate_model_budgets(
        &request.fields,
        settings.budget_reset,
        clocks,
        settings.database_tz,
    )
}

async fn load_team(
    team_id: &str,
    caller: &TeamCaller,
    effects: &dyn TeamUpdateEffects,
) -> Result<LiteLLMTeamTable, TeamUpdateError> {
    let Some(existing) = effects.find_team(team_id).await? else {
        if caller.user_role != Some(UserRole::ProxyAdmin) {
            return Err(TeamUpdateError::http(
                403,
                "You do not have access to this team",
            ));
        }
        return Err(TeamUpdateError::http(
            404,
            format!("Team not found, passed team_id={team_id}"),
        ));
    };
    Ok(existing)
}

async fn authorize(
    caller: &TeamCaller,
    existing: &LiteLLMTeamTable,
    effects: &dyn TeamUpdateEffects,
) -> Result<TeamRole, TeamUpdateError> {
    match effects
        .strongest_role(caller, &existing.fields.base)
        .await?
    {
        Some(role) => Ok(role),
        None => Err(TeamUpdateError::http(
            403,
            "You do not have access to this team",
        )),
    }
}
