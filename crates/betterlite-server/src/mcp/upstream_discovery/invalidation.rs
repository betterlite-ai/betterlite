use crate::mcp::oauth_caches::MCPPerUserTokenCache;
use crate::mcp::outbound_credentials::{
    InvalidatableOAuthTokenStore, TokenCacheBackend, TokenStoreUnavailable,
};
use std::future::Future;

pub trait TokenInvalidation: Sync {
    fn invalidate(
        &self,
        user: &str,
        server: &str,
    ) -> impl Future<Output = Result<(), TokenStoreUnavailable>> + Send;
}
pub struct OAuthStore<'store>(pub &'store dyn InvalidatableOAuthTokenStore);
impl TokenInvalidation for OAuthStore<'_> {
    async fn invalidate(&self, user: &str, server: &str) -> Result<(), TokenStoreUnavailable> {
        self.0.invalidate(user, server).await;
        Ok(())
    }
}
impl<Backend> TokenInvalidation for MCPPerUserTokenCache<Backend>
where
    Backend: TokenCacheBackend,
{
    async fn invalidate(&self, user: &str, server: &str) -> Result<(), TokenStoreUnavailable> {
        self.delete(user, server).await;
        Ok(())
    }
}
