use betterlite_config::sections::team_create::{
    Settings as LegacyDefaults, applies_default, effective_max_budget,
};
use betterlite_config::sections::team_limits::{Settings as TeamLimitSettings, TeamParamField};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};

use crate::team_limits::defaults::{
    Caller, TeamParamValue, default_team_param, should_auto_add_team_creator,
};
use crate::team_request_contracts::create::NewTeamRequest;

use super::error::TeamCreateError;

// The default_team_params loop, then the first default_team_settings entry for max_budget.
// budget_duration is the one field an explicit null suppresses: it asks for a budget that never resets.
pub fn apply_defaults(
    request: &mut NewTeamRequest,
    team_limits: &TeamLimitSettings,
    legacy: &LegacyDefaults,
) -> Result<(), TeamCreateError> {
    if request.team.organization_id.is_none() {
        if let Some(TeamParamValue::Text(value)) =
            default_team_param(team_limits, TeamParamField::OrganizationId)
        {
            request.team.organization_id = Some(value);
        }
    }
    apply_budget(request, team_limits)?;
    apply_duration(request, team_limits);
    apply_tpm(request, team_limits);
    apply_rpm(request, team_limits);
    apply_permissions(request, team_limits);
    if request.team.max_budget.is_none() {
        request.team.max_budget = legacy.legacy_max_budget().or_else(|| {
            effective_max_budget(team_limits.default_team_params.as_ref(), legacy)
        });
    }
    Ok(())
}

fn apply_budget(
    request: &mut NewTeamRequest,
    settings: &TeamLimitSettings,
) -> Result<(), TeamCreateError> {
    if request.team.max_budget.is_some() {
        return Ok(());
    }
    let Some(default_value) = default_team_param(settings, TeamParamField::MaxBudget) else {
        return Ok(());
    };
    let TeamParamValue::Money(amount) = default_value else {
        return Ok(());
    };
    request.team.max_budget = Some(amount.0);
    Ok(())
}

fn apply_duration(request: &mut NewTeamRequest, settings: &TeamLimitSettings) {
    if request.team.budget_duration.is_some() || !applies_default("budget_duration", was_sent(request)) {
        return;
    }
    if let Some(TeamParamValue::Text(value)) =
        default_team_param(settings, TeamParamField::BudgetDuration)
    {
        request.team.budget_duration = Some(value);
    }
}

fn apply_tpm(request: &mut NewTeamRequest, settings: &TeamLimitSettings) {
    if request.team.tpm_limit.is_some() {
        return;
    }
    if let Some(TeamParamValue::Integer(value)) =
        default_team_param(settings, TeamParamField::TpmLimit)
    {
        request.team.tpm_limit = Some(value);
    }
}

fn apply_rpm(request: &mut NewTeamRequest, settings: &TeamLimitSettings) {
    if request.team.rpm_limit.is_some() {
        return;
    }
    if let Some(TeamParamValue::Integer(value)) =
        default_team_param(settings, TeamParamField::RpmLimit)
    {
        request.team.rpm_limit = Some(value);
    }
}

fn apply_permissions(request: &mut NewTeamRequest, settings: &TeamLimitSettings) {
    if request.team.team_member_permissions.is_some() {
        return;
    }
    if let Some(TeamParamValue::Texts(values)) =
        default_team_param(settings, TeamParamField::TeamMemberPermissions)
    {
        request.team.team_member_permissions = Some(values);
    }
}

// the request's model_fields_set: a key present in the body counts even when its value is null
fn was_sent(request: &NewTeamRequest) -> bool {
    matches!(
        &request.raw,
        JsonData::Object(fields) if fields.contains_key("budget_duration")
    )
}

// _should_auto_add_team_creator, then the roster check that skips a creator already listed
pub fn add_creator(
    request: &mut NewTeamRequest,
    caller: &Caller,
    settings: &TeamLimitSettings,
) {
    if !should_auto_add_team_creator(caller, settings) {
        return;
    }
    let Some(user_id) = caller.user_id.as_deref() else {
        return;
    };
    let present = request
        .team
        .members_with_roles
        .iter()
        .any(|member| member.base.user_id.as_deref() == Some(user_id));
    if present {
        return;
    }
    request.team.members_with_roles.push(Member {
        base: MemberBase {
            user_id: Some(user_id.to_owned()),
            user_email: None,
        },
        role: MemberRole::Admin,
    });
}
