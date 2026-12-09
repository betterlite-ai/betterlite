use async_trait::async_trait;
use betterlite_db::postgres_store::session::PostgresStore;

use super::error::ScimReferenceError;
use super::ports::ScimUserReferences;

const DELETE_INVITATIONS_SQL: &str = r#"DELETE FROM "LiteLLM_InvitationLink" WHERE "user_id" = $1 OR "created_by" = $1 OR "updated_by" = $1"#;
const DELETE_ORGANIZATION_MEMBERSHIPS_SQL: &str =
    r#"DELETE FROM "LiteLLM_OrganizationMembership" WHERE "user_id" = $1"#;
const DELETE_TEAM_MEMBERSHIPS_SQL: &str =
    r#"DELETE FROM "LiteLLM_TeamMembership" WHERE "user_id" = $1"#;

pub struct PostgresScimUserReferences<'deps> {
    pub store: &'deps PostgresStore,
}

impl PostgresScimUserReferences<'_> {
    async fn delete(&self, sql: &str, user_id: &str) -> Result<(), ScimReferenceError> {
        let client = self
            .store
            .session()
            .await
            .map_err(ScimReferenceError::Session)?;
        client
            .execute(sql, &[&user_id])
            .await
            .map_err(ScimReferenceError::Statement)?;
        Ok(())
    }
}

#[async_trait]
impl ScimUserReferences for PostgresScimUserReferences<'_> {
    async fn delete_invitations(&self, user_id: &str) -> Result<(), ScimReferenceError> {
        self.delete(DELETE_INVITATIONS_SQL, user_id).await
    }

    async fn delete_organization_memberships(
        &self,
        user_id: &str,
    ) -> Result<(), ScimReferenceError> {
        self.delete(DELETE_ORGANIZATION_MEMBERSHIPS_SQL, user_id)
            .await
    }

    async fn delete_team_memberships(&self, user_id: &str) -> Result<(), ScimReferenceError> {
        self.delete(DELETE_TEAM_MEMBERSHIPS_SQL, user_id).await
    }
}
