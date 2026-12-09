use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;

use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};
use crate::team_member_bulk::ports::{AddedMembers, BulkMemberAdd};
use crate::team_member_writes::error::MemberWriteError;
use crate::team_request_contracts::bulk_add::{
    BulkTeamMemberAddRequest, BulkTeamMemberAddResponse, TeamMemberAddResult,
};

const MAX_BATCH_SIZE: usize = 500;
const ALL_USERS_RESTRICTED: &str = "`all_users=true` is restricted to PROXY_ADMIN. Org/team admins must specify explicit member lists.";

// bulk_team_member_add: one delegated team_member_add, whose failure still answers 200 with per-member results.
pub struct BulkTeamMemberAdd<'tables> {
    pub member_add: Option<&'tables dyn BulkMemberAdd>,
}

impl BulkTeamMemberAdd<'_> {
    pub async fn run(
        &self,
        request: &BulkTeamMemberAddRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<BulkTeamMemberAddResponse, MemberWriteError> {
        let Some(member_add) = self.member_add else {
            return Err(MemberWriteError::Detail {
                status: 500_u16,
                message: CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
            });
        };
        let members = members_for(request, member_add, auth).await?;
        let delegated = TeamMemberAddRequest {
            member: OneOrMany::Many(members.clone()),
            team_id: request.team_id.clone(),
            max_budget_in_team: request.max_budget_in_team.map(|amount| amount.0),
            budget_duration: None,
            allowed_models: None,
        };
        let reply = member_add.add(&delegated, auth).await;
        match reply {
            Ok(added) => Ok(succeeded(&request.team_id, &members, &added)),
            Err(error) => {
                tracing::error!(
                    team_id = request.team_id.as_str(),
                    error = %error,
                    "the bulk team member add failed"
                );
                Ok(all_failed(&request.team_id, &members, &error))
            }
        }
    }
}

// all_users replaces whatever the caller supplied, and both limits run after the replacement.
async fn members_for(
    request: &BulkTeamMemberAddRequest,
    member_add: &dyn BulkMemberAdd,
    auth: &UserAPIKeyAuth,
) -> Result<Vec<Member>, MemberWriteError> {
    let members = if request.all_users == Some(true) {
        if auth.extra.user_role != Some(UserRole::ProxyAdmin) {
            return Err(MemberWriteError::Detail {
                status: 403_u16,
                message: ALL_USERS_RESTRICTED.to_owned(),
            });
        }
        member_add
            .all_users()
            .await?
            .into_iter()
            .map(|user| Member {
                base: MemberBase {
                    user_id: Some(user.user_id),
                    user_email: user.user_email,
                },
                role: MemberRole::User,
            })
            .collect()
    } else {
        request.members.clone().unwrap_or_default()
    };
    if members.is_empty() {
        return Err(MemberWriteError::Detail {
            status: 400_u16,
            message: String::from("At least one member is required"),
        });
    }
    if members.len() > MAX_BATCH_SIZE {
        return Err(MemberWriteError::Detail {
            status: 400_u16,
            message: format!("Maximum {MAX_BATCH_SIZE} members can be added at once"),
        });
    }
    Ok(members)
}

fn succeeded(team_id: &str, members: &[Member], added: &AddedMembers) -> BulkTeamMemberAddResponse {
    let total = i64::try_from(members.len()).map_or(i64::MAX, |number| number);
    BulkTeamMemberAddResponse {
        team_id: team_id.to_owned(),
        results: matched_results(members, added),
        total_requested: total,
        successful_additions: total,
        failed_additions: 0_i64,
        updated_team: Some(added.updated_team.clone()),
    }
}

fn all_failed(
    team_id: &str,
    members: &[Member],
    error: &MemberWriteError,
) -> BulkTeamMemberAddResponse {
    let message = error.to_string();
    let results = members
        .iter()
        .map(|member| TeamMemberAddResult {
            user_id: member.base.user_id.clone(),
            user_email: member.base.user_email.clone(),
            success: false,
            error: Some(message.clone()),
            updated_user: None,
            updated_team_membership: None,
        })
        .collect();
    let total = i64::try_from(members.len()).map_or(i64::MAX, |number| number);
    BulkTeamMemberAddResponse {
        team_id: team_id.to_owned(),
        results,
        total_requested: total,
        successful_additions: 0_i64,
        failed_additions: total,
        updated_team: None,
    }
}

// _create_results_from_response: input order, the first matching row, and a match is not required to succeed.
fn matched_results(members: &[Member], added: &AddedMembers) -> Vec<TeamMemberAddResult> {
    members
        .iter()
        .map(|member| TeamMemberAddResult {
            user_id: member.base.user_id.clone(),
            user_email: member.base.user_email.clone(),
            success: true,
            error: None,
            updated_user: first_user(member, &added.updated_users),
            updated_team_membership: first_membership(member, &added.updated_team_memberships),
        })
        .collect()
}

fn first_user(
    member: &Member,
    users: &[BTreeMap<String, JsonData>],
) -> Option<BTreeMap<String, JsonData>> {
    let user_id = member
        .base
        .user_id
        .as_deref()
        .filter(|text| !text.is_empty());
    let user_email = member
        .base
        .user_email
        .as_deref()
        .filter(|text| !text.is_empty());
    users
        .iter()
        .find(|user| {
            user_id.is_some_and(|id| text_of(user.get("user_id")) == Some(id))
                || user_email.is_some_and(|email| text_of(user.get("user_email")) == Some(email))
        })
        .cloned()
}

fn first_membership(
    member: &Member,
    memberships: &[BTreeMap<String, JsonData>],
) -> Option<BTreeMap<String, JsonData>> {
    let user_id = member
        .base
        .user_id
        .as_deref()
        .filter(|text| !text.is_empty())?;
    memberships
        .iter()
        .find(|membership| text_of(membership.get("user_id")) == Some(user_id))
        .cloned()
}

fn text_of(value: Option<&JsonData>) -> Option<&str> {
    match value {
        Some(JsonData::String(text)) => Some(text),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}
