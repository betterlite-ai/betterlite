use betterlite_auth::management_routes::KEY_MANAGEMENT_ROUTES;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_config::sections::team_state::AvailableTeams;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::permissions::BASELINE_PERMISSIONS;

use crate::team_limits::defaults::{Caller, is_available_team};
use crate::team_member_bulk::ports::TeamPermissionTables;
use crate::team_member_resets::ports::ResetTeams;
use crate::team_member_writes::error::{InternalFailure, MemberWriteError};
use crate::team_request_contracts::permissions::{PermissionGetResponse, PermissionUpdateRequest};

// team_member_permissions and update_team_member_permissions: one B737 read, then the asymmetric scope checks.
pub struct TeamMemberPermissions<'deps> {
    pub lookup: Option<&'deps dyn ResetTeams>,
    pub tables: Option<&'deps dyn TeamPermissionTables>,
    pub access: Option<&'deps TeamAccess>,
    pub available_teams: &'deps AvailableTeams,
}

impl TeamMemberPermissions<'_> {
    pub async fn read(
        &self,
        team_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<PermissionGetResponse, MemberWriteError> {
        let (row, caller) = self.resolved(team_id, auth).await?;
        let team = &row.team;
        if !user_api_key_has_admin_view(auth)
            && !allows(self.access, &caller, team).await?
            && !self.available(&team.fields.base.team_id, &caller)?
        {
            return Err(denied("/team/member_add", &team.fields.base.team_id));
        }
        let permissions = team
            .fields
            .base
            .team_member_permissions
            .clone()
            .unwrap_or_else(|| {
                BASELINE_PERMISSIONS
                    .iter()
                    .map(|route| route.value().to_owned())
                    .collect()
            });
        Ok(PermissionGetResponse {
            team_id: team_id.to_owned(),
            team_member_permissions: Some(permissions),
            all_available_permissions: KEY_MANAGEMENT_ROUTES
                .iter()
                .map(|route| (*route).to_owned())
                .collect(),
        })
    }

    // This handler has no management_endpoint_wrapper: it stores the list as supplied and returns the plain row.
    pub async fn update(
        &self,
        request: &PermissionUpdateRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<LiteLLMTeamTable, MemberWriteError> {
        let Some(tables) = self.tables else {
            return Err(no_db());
        };
        let (row, caller) = self.resolved(&request.team_id, auth).await?;
        let team = &row.team;
        if !allows(self.access, &caller, team).await? {
            return Err(denied(
                "/team/permissions_update",
                &team.fields.base.team_id,
            ));
        }
        let updated = tables
            .update_permissions(&request.team_id, &request.team_member_permissions)
            .await?;
        updated.ok_or_else(|| MemberWriteError::Detail {
            status: 404_u16,
            message: format!("Team not found, passed team_id={}", request.team_id),
        })
    }

    async fn resolved(
        &self,
        team_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<(LiteLLMTeamTableCachedObj, TeamCaller), MemberWriteError> {
        let row = self.team(team_id).await?;
        let caller = TeamCaller::try_from(auth)?;
        Ok((row, caller))
    }

    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, MemberWriteError> {
        let Some(lookup) = self.lookup else {
            return Err(no_db());
        };
        Ok(lookup.team(team_id).await?)
    }

    fn available(&self, team_id: &str, caller: &TeamCaller) -> Result<bool, MemberWriteError> {
        match self.available_teams {
            AvailableTeams::Absent => Ok(false),
            AvailableTeams::Configured(teams) => Ok(is_available_team(
                team_id,
                &Caller {
                    user_id: caller.user_id.clone(),
                    user_role: caller.user_role,
                },
                Some(teams),
            )),
            AvailableTeams::Invalid(defect) => Err(MemberWriteError::Internal(
                InternalFailure::AvailableTeams(defect.clone()),
            )),
        }
    }
}

fn no_db() -> MemberWriteError {
    MemberWriteError::Detail {
        status: 500_u16,
        message: String::from("No db connected"),
    }
}

// Both routes keep the diagnostic LiteLLM raised, including the route name it hardcodes.
fn denied(route: &str, team_id: &str) -> MemberWriteError {
    MemberWriteError::Detail {
        status: 403_u16,
        message: format!(
            "Call not allowed. User not proxy admin OR team admin. route={route}, team_id={team_id}"
        ),
    }
}

async fn allows(
    access: Option<&TeamAccess>,
    caller: &TeamCaller,
    team: &LiteLLMTeamTable,
) -> Result<bool, MemberWriteError> {
    let Some(access) = access else {
        return Ok(false);
    };
    Ok(access
        .allows(caller, &team.fields.base, &TEAM_OR_ORG_ADMIN)
        .await?)
}
