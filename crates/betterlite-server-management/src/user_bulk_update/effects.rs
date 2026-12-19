use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use secrecy::SecretString;

use crate::key_patch_fields::Row;
use crate::password_policy::bulk::Verdict;
use crate::proxy_request_contracts::user::UpdateUserRequest;
use crate::user_contracts::bulk_update::UserUpdateResult;
use crate::user_update::effects::UserUpdateAudit;
use crate::user_update::service::{UpdateCaller, UpdateSettings};

use super::error::BulkError;

#[derive(Clone, Debug)]
pub struct SnapshotUser {
    pub user_id: String,
    pub user_email: Option<String>,
}

#[async_trait]
pub trait BulkEffects: Send + Sync {
    fn database_connected(&self) -> bool;
    async fn snapshot(&self) -> Result<Vec<SnapshotUser>, BulkError>;
    async fn write_all(&self, patch: &Row) -> Result<(), BulkError>;
    async fn evict_user(&self, id: &str) -> Result<(), BulkError>;
    async fn preflight(&self, passwords: &[SecretString]) -> Result<Vec<Verdict>, BulkError>;
    async fn update_user(
        &self,
        request: &UpdateUserRequest,
        caller: &UpdateCaller<'_>,
        settings: &UpdateSettings<'_>,
    ) -> Result<JsonData, BulkError>;
    fn schedule_audit(&self, audit: UserUpdateAudit) -> Result<(), BulkError>;
    fn result(&self, user: &SnapshotUser, patch: &Row) -> Result<UserUpdateResult, BulkError> {
        Ok(result(user, patch))
    }
}

#[must_use]
pub fn result(user: &SnapshotUser, patch: &Row) -> UserUpdateResult {
    let mut updated = patch.clone();
    updated.insert("user_id".to_owned(), JsonData::String(user.user_id.clone()));
    UserUpdateResult {
        user_id: Some(user.user_id.clone()),
        user_email: user.user_email.clone(),
        success: true,
        error: None,
        updated_user: Some(Payload(updated)),
    }
}
