use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_prometheus::collector_factory::collector::Collector;

use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};
use crate::team_member_delete::error::MemberDeleteError;
use crate::team_member_delete::request::MemberDeleteInput;
use crate::team_member_delete::service::TeamMemberDelete;
use crate::team_member_writes::add::TeamMemberAdd;
use crate::team_member_writes::error::MemberWriteError;

// team_member_add behind a port, so the roster batch needs no database client of its own.
#[async_trait]
pub trait TeamMembershipAdd: Send + Sync {
    async fn add_member(
        &self,
        user_id: &str,
        team_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), MemberWriteError>;
}

// _add_user_to_team: team_member_add with the member's role fixed to "user".
#[async_trait]
impl<Gauge: Collector + Send + Sync> TeamMembershipAdd for TeamMemberAdd<'_, Gauge> {
    async fn add_member(
        &self,
        user_id: &str,
        team_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), MemberWriteError> {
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
        self.add_members(&request, auth).await?;
        Ok(())
    }
}

// team_member_delete behind a port, so the roster batch never reads a session of its own.
#[async_trait]
pub trait TeamMembershipRemove: Send + Sync {
    async fn remove_member(
        &self,
        user_id: &str,
        team_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), MemberDeleteError>;
}

// _remove_user_from_team: team_member_delete addressed by user_id, never by email.
#[async_trait]
impl<Gauge: Collector + Send + Sync> TeamMembershipRemove for TeamMemberDelete<'_, Gauge> {
    async fn remove_member(
        &self,
        user_id: &str,
        team_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), MemberDeleteError> {
        let input = MemberDeleteInput {
            team_id: Some(team_id.to_owned()),
            user_id: Some(user_id.to_owned()),
            user_email: None,
        };
        self.delete_member(&input, auth).await?;
        Ok(())
    }
}
