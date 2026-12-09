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
    async fn evict(&self, hashed: &str) -> Result<(), KeySpendResetError> {
        self.invalidation.delete_cache_key_object(hashed).await;
        Ok(())
    }
}
