use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;

#[derive(Debug, thiserror::Error)]
#[error("the auth invalidation cache refused the change")]
pub struct InvalidationFailure;

// delete_cache_key_objects and evict_and_broadcast as the post-commit step calls them
#[async_trait]
pub trait BatchInvalidation: Send + Sync {
    async fn delete_key_objects(&self, hashed_tokens: &[String])
    -> Result<(), InvalidationFailure>;

    async fn evict_and_broadcast(&self, cache_keys: &[String]) -> Result<(), InvalidationFailure>;
}

pub struct AuthBatchInvalidation<'deps> {
    pub invalidation: &'deps AuthInvalidation,
}

#[async_trait]
impl BatchInvalidation for AuthBatchInvalidation<'_> {
    async fn delete_key_objects(
        &self,
        hashed_tokens: &[String],
    ) -> Result<(), InvalidationFailure> {
        self.invalidation
            .delete_cache_key_objects(hashed_tokens)
            .await;
        Ok(())
    }

    async fn evict_and_broadcast(&self, cache_keys: &[String]) -> Result<(), InvalidationFailure> {
        self.invalidation
            .transport
            .evict_and_broadcast(cache_keys, self.invalidation)
            .await;
        Ok(())
    }
}
