use super::Lists;
use crate::mcp::oauth_caches::MCPPerUserTokenCache;
use crate::mcp::outbound_credentials::{
    InvalidatableOAuthTokenStore, TokenCacheBackend, TokenStoreUnavailable,
};
use std::future::Future;

pub trait TokenInvalidation {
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
impl<Backend: TokenCacheBackend> TokenInvalidation for MCPPerUserTokenCache<Backend> {
    async fn invalidate(&self, user: &str, server: &str) -> Result<(), TokenStoreUnavailable> {
        self.delete(user, server).await;
        Ok(())
    }
}
impl Lists {
    pub async fn invalidate_user_oauth<Store: TokenInvalidation, Legacy: TokenInvalidation>(
        &self,
        user: &str,
        server: &str,
        store: &Store,
        legacy: &Legacy,
    ) {
        self.invalidate(server);
        if let Err(error) = store.invalidate(user, server).await {
            tracing::warn!(
                "Failed to invalidate cached MCP OAuth token for user={user} server={server}: {error}"
            );
        }
        if let Err(error) = legacy.invalidate(user, server).await {
            tracing::warn!(
                "Failed to drop legacy cached MCP OAuth token for user={user} server={server}: {error}"
            );
        }
    }
}
