use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_config::sections::team_admin_fields::{
    EDITABLE_FIELDS_SETTING, may_edit_member_key_budgets,
};
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::team_access::access::is_team_admin;

use super::deps::PatchDeps;
use crate::key_management::error::{CaughtFailure, DetailValue};
use crate::key_regenerate::error::{exception, team_failure};
use crate::team_admin_fields::key::{edit_verdict, request_or_raise};

// ast-grep-ignore: no-long-names - the LiteLLM helper this task owns
pub async fn acting_as_team_admin_for_key_update(
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
) -> Result<bool, CaughtFailure> {
    let is_proxy_admin = deps.caller.is_proxy_admin();
    let caller_user_id = deps.caller.user_id.as_deref();
    if is_proxy_admin
        || existing.team_id.is_none()
        || existing.user_id.is_none()
        || existing.user_id.as_deref() == caller_user_id
    {
        return Ok(false);
    }
    let Some(team_id) = existing.team_id.as_deref() else {
        return Ok(false);
    };
    let Some(team) = deps.checks.fresh_team(team_id).await? else {
        let missing = TeamLookupError::TeamNotFound {
            team_id: team_id.to_owned(),
        };
        return Err(team_failure(&missing));
    };
    let team_caller = deps.caller.team_caller();
    if !is_team_admin(&team_caller, &team.team.fields.base) {
        return Ok(false);
    }
    let enabled = may_edit_member_key_budgets(deps.settings.entries.get(EDITABLE_FIELDS_SETTING));
    let verdict =
        edit_verdict(data, existing, enabled).map_err(|error| exception(error.to_string()))?;
    request_or_raise(verdict).map_err(|forbidden| CaughtFailure::Http {
        status: 403,
        detail: DetailValue::Text(forbidden.to_string()),
    })?;
    Ok(true)
}
