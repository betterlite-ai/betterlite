use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;

use crate::key_spend_reset::error::KeySpendResetError;
use crate::key_spend_reset::ports::KeyEviction;

// _delete_cache_key_object: the last write of the handler, after every durable change has landed.
pub struct AuthEviction<'invalidation> {
    pub invalidation: &'invalidation AuthInvalidation,
}

#[async_trait]
impl KeyEviction for AuthEviction<'_> {
    // B734's delegation: the oracle's reset cases check the eviction event against LiteLLM, not a unit test here
    #[cfg_attr(test, mutants::skip)]
    async fn evict(&self, hashed: &str) -> Result<(), KeySpendResetError> {
        self.invalidation.delete_cache_key_object(hashed).await;
        Ok(())
    }
}
