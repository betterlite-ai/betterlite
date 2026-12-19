use std::slice::from_ref;

use betterlite_db::team_rows::member::{Member, MemberRole};
use betterlite_db::team_rows::team::TeamBase;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;

use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};
use crate::team_limits::defaults::{Caller, is_available_team};
use crate::team_member_identity::error::TeamMemberIdentityError;

// the team row and the request the permission step reads, beside the caller and the configured available teams
pub struct AddPermissions<'input> {
    pub team: &'input TeamBase<String>,
    pub request: &'input TeamMemberAddRequest,
    pub caller: &'input TeamCaller,
    pub available_teams: Option<&'input [String]>,
}

// ast-grep-ignore: no-long-names - LiteLLM's function name, so every route task that calls it reads the same as its Python
pub async fn validate_team_member_add_permissions(
    access: &TeamAccess,
    input: &AddPermissions<'_>,
) -> Result<(), TeamMemberIdentityError> {
    if access
        .allows(input.caller, input.team, &TEAM_OR_ORG_ADMIN)
        .await?
    {
        return Ok(());
    }
    let team_id = input.team.team_id.as_str();
    let caller = Caller {
        user_id: input.caller.user_id.clone(),
        user_role: input.caller.user_role,
    };
    if !is_available_team(team_id, &caller, input.available_teams) {
        return Err(TeamMemberIdentityError::NotAllowed {
            team_id: team_id.to_owned(),
        });
    }
    if input.request.max_budget_in_team.is_some()
        || input.request.budget_duration.is_some()
        || input.request.allowed_models.is_some()
    {
        return Err(TeamMemberIdentityError::SelfJoinControls);
    }
    let members: &[Member] = match &input.request.member {
        OneOrMany::One(single) => from_ref(single),
        OneOrMany::Many(many) => many,
    };
    let caller_id = input.caller.user_id.as_deref().filter(|id| !id.is_empty());
    for member in members {
        if member.role != MemberRole::User {
            return Err(TeamMemberIdentityError::SelfJoinAdmin);
        }
        let member_id = member.base.user_id.as_deref().filter(|id| !id.is_empty());
        if caller_id.is_none() || member_id != caller_id {
            return Err(TeamMemberIdentityError::SelfJoinIdentity);
        }
    }
    Ok(())
}
