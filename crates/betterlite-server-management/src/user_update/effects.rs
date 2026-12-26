use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;

use crate::key_patch_fields::Row;
use crate::user_update::error::UserUpdateError;

// The first lookup the helper runs: a truthy user_id, otherwise the exact email.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserSelector<'selector> {
    UserId(&'selector str),
    Email(&'selector str),
}

// One asynchronously scheduled user audit, already carrying the before/after JSON strings.
pub struct UserUpdateAudit {
    pub user_id: String,
    pub changed_by: Option<String>,
    pub before_value: Option<String>,
    pub after_value: String,
}

// Every side effect the update helper performs, so the ordering is provable without a database.
#[async_trait]
pub trait UserUpdateEffects: Send + Sync {
    fn database_connected(&self) -> bool;

    // The id an email-only update inserts with, a constructor dependency rather than a hidden random source.
    fn new_user_id(&self) -> String;

    async fn find_first(
        &self,
        selector: UserSelector<'_>,
    ) -> Result<Option<LiteLLMUserTable>, UserUpdateError>;

    async fn email_matches(&self, email: &str) -> Result<Vec<LiteLLMUserTable>, UserUpdateError>;

    async fn hash_password(
        &self,
        values: &mut Row,
        prevalidated: bool,
    ) -> Result<(), UserUpdateError>;

    async fn prepare_metadata(
        &self,
        request: &Row,
        values: &mut Row,
        existing_metadata: &Row,
    ) -> Result<(), UserUpdateError>;

    async fn upsert_object_permission(
        &self,
        values: &mut Row,
        existing_id: Option<&str>,
    ) -> Result<Option<String>, UserUpdateError>;

    async fn update_user(
        &self,
        user_id: &str,
        values: &Row,
    ) -> Result<Option<JsonData>, UserUpdateError>;

    async fn insert_user(&self, values: &Row) -> Result<Option<JsonData>, UserUpdateError>;

    async fn reread_user(&self, user_id: &str)
    -> Result<Option<LiteLLMUserTable>, UserUpdateError>;

    async fn revoke_ui_sessions(&self, user_id: &str) -> Result<usize, UserUpdateError>;

    fn schedule_audit(&self, audit: UserUpdateAudit) -> Result<(), UserUpdateError>;

    async fn invalidate_spend(&self, user_id: &str) -> Result<(), UserUpdateError>;

    async fn evict_user(&self, user_id: &str) -> Result<(), UserUpdateError>;

    async fn delete_cache_key(&self, key: &str) -> Result<(), UserUpdateError>;
}
