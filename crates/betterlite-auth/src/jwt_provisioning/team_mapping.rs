use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_error_types::ProxyErrorTypes;

use crate::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use crate::user_roles::UserRole;

use super::error::ProvisioningError;
use super::ports::ProvisioningWrites;

// map_user_to_teams: no user or team means nothing to do, and a roster that already lists the user is left alone.
pub async fn map_user_to_teams(
    user: Option<&LiteLLMUserTable>,
    team: Option<&LiteLLMTeamTable>,
    writes: &dyn ProvisioningWrites,
) -> Result<(), ProvisioningError> {
    let (Some(user_object), Some(team_object)) = (user, team) else {
        return Ok(());
    };
    if already_a_member(team_object, &user_object.user_id) {
        return Ok(());
    }
    let principal = proxy_admin_principal()?;
    match writes
        .add_team_member(&user_object.user_id, team_object, &principal)
        .await
    {
        Ok(()) => {
            tracing::debug!(
                user_id = %user_object.user_id,
                team_id = %team_object.fields.base.team_id,
                "Successfully added user to team"
            );
            Ok(())
        }
        // a duplicate survives a roster that went stale between the check and the write
        Err(ProvisioningError::Proxy(exception))
            if exception.error_type == ProxyErrorTypes::TeamMemberAlreadyInTeam.to_string() =>
        {
            tracing::debug!(
                user_id = %user_object.user_id,
                team_id = %team_object.fields.base.team_id,
                "User is already a member of team"
            );
            Ok(())
        }
        Err(error) => Err(error),
    }
}

// `if member.user_id and member.user_id == user_object.user_id`: an absent or empty id never matches.
fn already_a_member(team: &LiteLLMTeamTable, user_id: &str) -> bool {
    team.fields
        .base
        .members_with_roles
        .iter()
        .any(|member| match member.base.user_id.as_deref() {
            Some(member_id) if !member_id.is_empty() => member_id == user_id,
            Some(_) | None => false,
        })
}

// UserAPIKeyAuth(user_role=LitellmUserRoles.PROXY_ADMIN): the internal service principal the add runs as.
fn proxy_admin_principal() -> Result<UserAPIKeyAuth, ProvisioningError> {
    let mut fields = BTreeMap::new();
    fields.insert(
        String::from("user_role"),
        JsonData::String(UserRole::ProxyAdmin.to_string()),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).map_err(ProvisioningError::from)
}
