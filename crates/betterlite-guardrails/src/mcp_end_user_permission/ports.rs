use async_trait::async_trait;
use betterlite_auth::auth_end_users::object::EndUserObjectError;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;

#[async_trait]
pub trait EndUserPermissions: Send + Sync {
    async fn end_user(
        &self,
        end_user_id: &str,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError>;
}

#[async_trait]
pub trait AccessGroupServers: Send + Sync {
    // The access group resolver logs a failed expansion and returns an empty list.
    async fn servers(&self, access_groups: &[String]) -> Vec<String>;
}
