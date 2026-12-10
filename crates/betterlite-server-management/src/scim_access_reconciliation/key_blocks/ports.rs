use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use secrecy::{ExposeSecret as _, SecretString};

use super::error::ScimKeyRowError;

// VerificationTokenRepository.find_many: when blocking, the rows that are not blocked yet, and when unblocking, the rows that are blocked.
#[async_trait]
pub trait ScimKeyRows: Send + Sync {
    async fn candidate_keys(
        &self,
        user_id: &str,
        blocked: bool,
    ) -> Result<Vec<LiteLLMVerificationToken>, ScimKeyRowError>;

    async fn write_block(
        &self,
        token: &SecretString,
        blocked: bool,
        metadata: &Payload,
    ) -> Result<(), ScimKeyRowError>;
}

// _delete_cache_key_object: B734 owns the eviction and its best-effort warning policy.
#[async_trait]
pub trait ScimKeyEviction: Send + Sync {
    async fn evict_key_object(&self, hashed_token: &SecretString);
}

pub struct AuthStoreKeyEviction<'deps> {
    pub invalidation: &'deps AuthInvalidation,
}

#[async_trait]
impl ScimKeyEviction for AuthStoreKeyEviction<'_> {
    async fn evict_key_object(&self, hashed_token: &SecretString) {
        self.invalidation
            .delete_cache_key_object(hashed_token.expose_secret())
            .await;
    }
}
