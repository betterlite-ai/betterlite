use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess, TeamRole};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;

use crate::team_fields::rows::CallerRole;

// The four team_info refusals: the three HTTPException(403) branches and a failed B800 scope read.
#[derive(Debug, thiserror::Error)]
pub enum MembershipError {
    #[error("Team key for team={key_team} not authorized to access this team={team}")]
    OtherTeamKey { key_team: String, team: String },
    #[error(
        "API key not authorized to access this team={team}. No user_id or team_id associated with this key."
    )]
    AnonymousKey { team: String },
    #[error("User={user_id} not authorized to access this team={team}")]
    User { user_id: String, team: String },
    #[error(transparent)]
    Access(#[from] TeamAccessError),
}

impl MembershipError {
    pub(crate) fn status(&self) -> u16 {
        match self {
            Self::OtherTeamKey { .. } | Self::AnonymousKey { .. } | Self::User { .. } => 403,
            Self::Access(error) => error.status().unwrap_or(400),
        }
    }
}

// validate_membership: an admin role or the matching team key first, then the roster, then B800's admin scope
pub async fn validate_membership(
    caller: &TeamCaller,
    team: &LiteLLMTeamTable,
    access: &TeamAccess,
) -> Result<(), MembershipError> {
    if matches!(
        caller.user_role,
        Some(UserRole::ProxyAdmin | UserRole::ProxyAdminViewer)
    ) {
        return Ok(());
    }
    let team_id = team.fields.base.team_id.clone();
    if caller.team_id.as_deref() == Some(team_id.as_str()) {
        return Ok(());
    }
    let Some(user_id) = caller.user_id.as_deref() else {
        return Err(anonymous_denial(caller, team_id));
    };
    if team
        .fields
        .base
        .members_with_roles
        .iter()
        .any(|member| member.base.user_id.as_deref() == Some(user_id))
    {
        return Ok(());
    }
    if access
        .allows(caller, &team.fields.base, &TEAM_OR_ORG_ADMIN)
        .await?
    {
        return Ok(());
    }
    Err(MembershipError::User {
        user_id: user_id.to_owned(),
        team: team_id,
    })
}

fn anonymous_denial(caller: &TeamCaller, team: String) -> MembershipError {
    match caller.team_id.as_deref() {
        Some(key_team) => MembershipError::OtherTeamKey {
            key_team: key_team.to_owned(),
            team,
        },
        None => MembershipError::AnonymousKey { team },
    }
}

#[must_use]
pub const fn caller_role(role: TeamRole) -> CallerRole {
    match role {
        TeamRole::ProxyAdmin => CallerRole::ProxyAdmin,
        TeamRole::OrgAdmin => CallerRole::OrgAdmin,
        TeamRole::TeamAdmin => CallerRole::TeamAdmin,
    }
}
