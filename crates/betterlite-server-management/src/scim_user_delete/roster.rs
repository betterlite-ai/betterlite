use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_prometheus::collector_factory::collector::Collector;

use crate::team_member_delete::error::MemberDeleteError;
use crate::team_member_delete::request::MemberDeleteInput;
use crate::team_member_delete::service::TeamMemberDelete;

// team_member_delete(data=TeamMemberDeleteRequest(team_id, user_id), user_api_key_dict=proxy_admin)
#[async_trait]
pub trait TeamMemberRemoval: Send + Sync {
    async fn remove_member(
        &self,
        team_id: &str,
        user_id: &str,
        principal: &UserAPIKeyAuth,
    ) -> Result<(), MemberDeleteError>;
}

#[async_trait]
impl<Gauge: Collector + Send + Sync> TeamMemberRemoval for TeamMemberDelete<'_, Gauge> {
    async fn remove_member(
        &self,
        team_id: &str,
        user_id: &str,
        principal: &UserAPIKeyAuth,
    ) -> Result<(), MemberDeleteError> {
        let input = MemberDeleteInput {
            team_id: Some(team_id.to_owned()),
            user_id: Some(user_id.to_owned()),
            user_email: None,
        };
        self.delete_member(&input, principal)
            .await
            .map(|_removed| ())
    }
}
