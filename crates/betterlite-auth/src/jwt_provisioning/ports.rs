use async_trait::async_trait;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::error::ProvisioningError;

// The two writes B765 needs from the server: B808's team_member_add and B10024's roster patch, plus the role row.
#[async_trait]
pub trait ProvisioningWrites: Send + Sync {
    // UserRepository(prisma_client).table.update(where user_id, data user_role): one column, and a failure is raised
    async fn update_user_role(&self, user_id: &str, role: &str) -> Result<(), ProvisioningError>;

    // team_member_add(data=TeamMemberAddRequest(member=Member(user_id, role="user")), user_api_key_dict=PROXY_ADMIN)
    async fn add_team_member(
        &self,
        user_id: &str,
        team: &LiteLLMTeamTable,
        principal: &UserAPIKeyAuth,
    ) -> Result<(), ProvisioningError>;

    // patch_team_membership(..., raise_on_error=False): every team is attempted and a failed write is never raised
    async fn patch_team_membership(
        &self,
        user_id: &str,
        teams_to_add: &[String],
        teams_to_remove: &[String],
    );
}

// B739's get_end_user_object, which the server hands in over its end-user rows and cache.
#[async_trait]
pub trait EndUserRead: Send + Sync {
    async fn get_end_user_object(
        &self,
        request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError>;
}
