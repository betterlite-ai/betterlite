use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use futures_util::future::join_all;

use crate::member_request_contracts::members::{
    OneOrMany, OrgMember, OrganizationMemberAddRequest, TeamMemberAddRequest,
};

pub const ORGANIZATION_ADD_PATH: &str = "/user/new";
pub const TEAM_MEMBER_ALREADY_IN_TEAM: &str = "team_member_already_in_team";

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct OrganizationAddError {
    pub message: String,
}

#[derive(Clone, Copy)]
pub struct OrganizationAddCall<'call> {
    pub request: &'call OrganizationMemberAddRequest,
    pub caller: &'call UserAPIKeyAuth,
    pub path: &'call str,
}

// organization_endpoints.organization_member_add, B828's service behind it
#[async_trait]
pub trait OrganizationMemberAdder: Send + Sync {
    async fn add_member(&self, call: OrganizationAddCall<'_>) -> Result<(), OrganizationAddError>;
}

// _add_user_to_organizations: one call per supplied id, duplicates included, with the caller's identity and the /user/new path; failures are discarded without a log.
pub async fn add_user_to_organizations(
    adder: &dyn OrganizationMemberAdder,
    user_id: &str,
    organizations: &[String],
    caller: &UserAPIKeyAuth,
) {
    let requests: Vec<OrganizationMemberAddRequest> = organizations
        .iter()
        .map(|organization_id| organization_add_request(user_id, organization_id))
        .collect();
    let calls = requests.iter().map(|request| OrganizationAddCall {
        request,
        caller,
        path: ORGANIZATION_ADD_PATH,
    });
    join_all(calls.map(|call| adder.add_member(call))).await;
}

fn organization_add_request(user_id: &str, organization_id: &str) -> OrganizationMemberAddRequest {
    OrganizationMemberAddRequest {
        member: OneOrMany::Many(vec![OrgMember {
            base: MemberBase {
                user_id: Some(user_id.to_owned()),
                user_email: None,
            },
            role: UserRole::InternalUser,
        }]),
        organization_id: organization_id.to_owned(),
        max_budget_in_organization: None,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TeamAddError {
    #[error("{message}")]
    Http { status: u16, message: String },
    #[error("{message}")]
    Proxy { error_type: String, message: String },
    #[error("{message}")]
    Other { message: String },
}

pub struct TeamAddCall<'call> {
    pub request: &'call TeamMemberAddRequest,
    pub caller: &'call UserAPIKeyAuth,
}

// team_endpoints.team_member_add, B808's service behind it
#[async_trait]
pub trait TeamMemberAdder: Send + Sync {
    async fn add_member(&self, call: &TeamAddCall<'_>) -> Result<(), TeamAddError>;
}

// _add_user_to_team: a known duplicate logs debug, every other HTTP failure logs error and is swallowed, and an unrelated exception is logged and rethrown.
pub async fn add_user_to_team(
    adder: &dyn TeamMemberAdder,
    user_id: &str,
    team_id: &str,
    caller: &UserAPIKeyAuth,
) -> Result<(), TeamAddError> {
    let request = TeamMemberAddRequest {
        member: OneOrMany::One(Member {
            base: MemberBase {
                user_id: Some(user_id.to_owned()),
                user_email: None,
            },
            role: MemberRole::User,
        }),
        team_id: team_id.to_owned(),
        max_budget_in_team: None,
        budget_duration: None,
        allowed_models: None,
    };
    match adder
        .add_member(&TeamAddCall {
            request: &request,
            caller,
        })
        .await
    {
        Ok(()) => Ok(()),
        Err(failure) => classify_team_failure(failure, user_id, team_id),
    }
}

fn classify_team_failure(
    failure: TeamAddError,
    user_id: &str,
    team_id: &str,
) -> Result<(), TeamAddError> {
    match failure {
        TeamAddError::Http { status, message } => {
            if status == 400 && already_member(&message) {
                tracing::debug!(user_id, team_id, "user is already a member of the team");
            } else {
                tracing::error!(user_id, team_id, "failed to add the user to the team");
            }
            Ok(())
        }
        TeamAddError::Proxy {
            error_type,
            message,
        } if already_member(&message) || error_type.contains(TEAM_MEMBER_ALREADY_IN_TEAM) => {
            tracing::debug!(user_id, team_id, "user is already a member of the team");
            Ok(())
        }
        TeamAddError::Other { message } if already_member(&message) => {
            tracing::debug!(user_id, team_id, "user is already a member of the team");
            Ok(())
        }
        remaining @ (TeamAddError::Proxy { .. } | TeamAddError::Other { .. }) => {
            tracing::error!(user_id, team_id, "failed to add the user to the team");
            Err(remaining)
        }
    }
}

fn already_member(message: &str) -> bool {
    if message.contains("already exists") {
        return true;
    }
    message.contains("doesn't exist")
}
