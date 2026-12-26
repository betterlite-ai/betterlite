use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use secrecy::SecretString;

use crate::key_patch_fields::Row;
use crate::password_policy::breach::BreachChecker;
use crate::password_policy::bulk::{Verdict, validate_passwords_bulk};
use crate::proxy_request_contracts::user::UpdateUserRequest;
use crate::user_update::effects::{UserUpdateAudit, UserUpdateEffects as _};
use crate::user_update::error::UserUpdateError;
use crate::user_update::service::{UpdateCaller, UpdateSettings, update_single_user};
use crate::user_update::store::PostgresUserUpdates;

use super::effects::{BulkEffects, SnapshotUser};
use super::error::BulkError;
use super::store;

pub struct PostgresBulk<'call> {
    pub users: &'call PostgresUserUpdates,
    pub checker: &'call BreachChecker,
}

#[async_trait]
impl BulkEffects for PostgresBulk<'_> {
    fn database_connected(&self) -> bool {
        self.users.database_connected()
    }

    // _user_table(prisma_client).find_many reads the reader, the update_many below writes the writer
    async fn snapshot(&self) -> Result<Vec<SnapshotUser>, BulkError> {
        let database = self
            .users
            .stores
            .as_ref()
            .ok_or_else(|| BulkError::HttpError {
                status: 500,
                message: String::from("Database not connected"),
            })?;
        store::snapshot(database.read_target()).await
    }

    async fn write_all(&self, patch: &Row) -> Result<(), BulkError> {
        let database = self
            .users
            .stores
            .as_ref()
            .ok_or_else(|| BulkError::HttpError {
                status: 500,
                message: String::from("Database not connected"),
            })?;
        let columns = (self.users.write_fields)(patch).map_err(UserUpdateError::from)?;
        store::update_all(&database.writer, &columns, patch).await
    }

    async fn evict_user(&self, id: &str) -> Result<(), BulkError> {
        self.users.evict_user(id).await?;
        Ok(())
    }

    async fn preflight(&self, passwords: &[SecretString]) -> Result<Vec<Verdict>, BulkError> {
        Ok(validate_passwords_bulk(passwords, &self.users.policy, self.checker).await)
    }

    async fn update_user(
        &self,
        request: &UpdateUserRequest,
        caller: &UpdateCaller<'_>,
        settings: &UpdateSettings<'_>,
    ) -> Result<JsonData, BulkError> {
        update_single_user(request, caller, settings, self.users)
            .await
            .map_err(BulkError::from)
    }

    fn schedule_audit(&self, audit: UserUpdateAudit) -> Result<(), BulkError> {
        self.users.schedule_audit(audit).map_err(BulkError::from)
    }
}
