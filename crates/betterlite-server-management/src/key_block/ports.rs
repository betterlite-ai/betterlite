use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::team::TeamBase;
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::error::KeyBlockError;

// The update's row plus the policies list its Prisma model carries: the shared token model has
// no policies field, and unblock_key answers with the Prisma record.
#[derive(Debug, Clone, Serialize)]
pub struct UpdatedToken {
    pub token: LiteLLMVerificationToken,
    pub policies: Vec<JsonData>,
}

// VerificationTokenRepository: find_unique before the update and once inside the access check
#[async_trait]
pub trait KeyBlockStore: Send + Sync {
    async fn find(&self, hash: &str) -> Result<Option<LiteLLMVerificationToken>, KeyBlockError>;

    // the whole row the update returns, or None when no row matched
    async fn update_blocked(
        &self,
        hash: &str,
        blocked: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<UpdatedToken>, KeyBlockError>;
}

// get_team_object(check_db_only=True) for the target key's team
#[async_trait]
pub trait KeyBlockTeams: Send + Sync {
    async fn load(&self, team_id: &str) -> Result<TeamBase<String>, KeyBlockError>;
}

// _delete_cache_key_object; B734 warns instead of failing, so a cache error never undoes the row
#[async_trait]
pub trait KeyCacheInvalidation: Send + Sync {
    async fn delete_cache_key_object(&self, hashed_token: &str) -> Result<(), InvalidationError>;
}

// B2304 decrypt_callback_vars, which leaves plaintext and undecryptable values as they are
#[async_trait]
pub trait CallbackVarDecryptor: Send + Sync {
    async fn decrypt(&self, metadata: &JsonValue) -> JsonValue;
}
