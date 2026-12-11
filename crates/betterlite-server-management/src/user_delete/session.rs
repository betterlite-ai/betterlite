use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::user_bulk_delete::rows::OrganizationGrant;
use crate::user_delete::error::UserDeleteError;

// delete_user's whole Prisma surface: each call is one statement, because the handler is not a transaction
#[async_trait]
pub trait UserDeleteSession: Send + Sync {
    fn database_connected(&self) -> bool;

    async fn org_admin_org_ids(&self, user_id: &str) -> Result<Vec<String>, UserDeleteError>;

    async fn target_org_memberships(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<OrganizationGrant>, UserDeleteError>;

    async fn user_by_id(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserDeleteError>;

    async fn teams_by_ids(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<LiteLLMTeamTable>, UserDeleteError>;

    async fn write_roster(&self, team_id: &str, members: &[Member]) -> Result<(), UserDeleteError>;

    async fn keys_for_users(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, UserDeleteError>;

    async fn delete_keys(&self, user_ids: &[String]) -> Result<(), UserDeleteError>;

    async fn delete_invitations(&self, user_ids: &[String]) -> Result<(), UserDeleteError>;

    async fn delete_org_memberships(&self, user_ids: &[String]) -> Result<(), UserDeleteError>;

    async fn delete_team_memberships(&self, user_ids: &[String]) -> Result<(), UserDeleteError>;

    async fn delete_users(&self, user_ids: &[String]) -> Result<u64, UserDeleteError>;
}
