use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_prometheus::collector_factory::collector::Collector;

use super::RosterWrite;
use super::error::RosterWriteError;
use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};
use crate::team_member_delete::request::MemberDeleteInput;
use crate::team_member_delete::service::TeamMemberDelete;
use crate::team_member_writes::add::TeamMemberAdd;

// The add and delete services behind one port: a roster write is one call into the service it names.
#[async_trait]
pub trait TeamMembershipWrite: Send + Sync {
    async fn write_member(
        &self,
        write: &RosterWrite,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), RosterWriteError>;
}

// B808's team_member_add and B1207's team_member_delete, matched by the write's direction.
pub struct TeamMemberWrites<'deps, Gauge: Collector> {
    pub add: TeamMemberAdd<'deps, Gauge>,
    pub delete: TeamMemberDelete<'deps, Gauge>,
}

// _add_user_to_team and _remove_user_from_team: the add fixes the member's role to "user", and the delete addresses the user by id, never by email.
#[async_trait]
impl<Gauge: Collector + Send + Sync> TeamMembershipWrite for TeamMemberWrites<'_, Gauge> {
    async fn write_member(
        &self,
        write: &RosterWrite,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), RosterWriteError> {
        match MemberRequest::from(write) {
            MemberRequest::Add(request) => {
                self.add.add_members(&request, auth).await?;
                Ok(())
            }
            MemberRequest::Remove(input) => {
                self.delete.delete_member(&input, auth).await?;
                Ok(())
            }
        }
    }
}

pub enum MemberRequest {
    Add(TeamMemberAddRequest),
    Remove(MemberDeleteInput),
}
impl From<&RosterWrite> for MemberRequest {
    fn from(write: &RosterWrite) -> Self {
        match write {
            RosterWrite::Add { user_id, team_id } => Self::Add(TeamMemberAddRequest {
                member: OneOrMany::One(Member {
                    base: MemberBase {
                        user_id: Some(user_id.clone()),
                        user_email: None,
                    },
                    role: MemberRole::User,
                }),
                team_id: team_id.clone(),
                max_budget_in_team: None,
                budget_duration: None,
                allowed_models: None,
            }),
            RosterWrite::Remove { user_id, team_id } => Self::Remove(MemberDeleteInput {
                team_id: Some(team_id.clone()),
                user_id: Some(user_id.clone()),
                user_email: None,
            }),
        }
    }
}
