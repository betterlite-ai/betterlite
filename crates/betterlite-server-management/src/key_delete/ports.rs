use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use super::caller::DeleteCaller;
use super::error::KeyDeleteError;

// the reads, archive write and deletes delete_verification_tokens performs
#[async_trait]
pub trait KeyDeleteTables: Send + Sync {
    async fn find_by_tokens(
        &self,
        hashed_tokens: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, KeyDeleteError>;

    async fn find_by_aliases(
        &self,
        key_aliases: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, KeyDeleteError>;

    async fn find_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, KeyDeleteError>;

    async fn archive(
        &self,
        rows: &[LiteLLMVerificationToken],
        caller: &DeleteCaller,
        litellm_changed_by: Option<&str>,
    ) -> Result<(), KeyDeleteError>;

    async fn delete_tokens(
        &self,
        hashed_tokens: &[String],
    ) -> Result<Option<u64>, KeyDeleteError>;

    async fn delete_token(&self, hashed_token: Option<&str>) -> Result<(), KeyDeleteError>;
}

// B878's JWT mapping broadcast and per-token auth cache eviction
#[async_trait]
pub trait KeyInvalidation: Send + Sync {
    async fn evict_jwt_mappings(&self, cache_keys: &[String]) -> Result<(), KeyDeleteError>;

    async fn delete_key_object(&self, hashed_token: &str) -> Result<(), KeyDeleteError>;
}

// B819's access-group membership sync from the previous groups to none
#[async_trait]
pub trait KeyGroupSync: Send + Sync {
    async fn detach(
        &self,
        key_token: &str,
        previous_access_group_ids: &[String],
    ) -> Result<(), KeyDeleteError>;
}
