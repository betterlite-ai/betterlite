use std::convert::Infallible;
use std::sync::Arc;

use betterlite_auth::oauth_tokens::transport::TOKEN_INFO_TIMEOUT;
use betterlite_db::oauth_token_resolution::UserTokenCaches;
use betterlite_mcp::outbound_credentials::collaborators::{
    BoxFuture, OAuthToken as ResolverToken, OAuthTokenStore as ResolverTokenStore,
    TokenStoreUnavailable as ResolverStoreUnavailable,
};
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::oauth_caches::MCPPerUserTokenCache;
use betterlite_server_mcp::mcp::outbound_credentials::authz_code_refresher::ports::ServerLookup;
use betterlite_server_mcp::mcp::outbound_credentials::dual_cache::DualCacheTokenCacheBackend;
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::adapters::{
    DbCredentialPersist, DbCredentialReader, PooledTokenPost,
};
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::chain::PerUserStoreBuilder;
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::lazy::LazyPerUserOAuthTokenStore;
use betterlite_server_mcp::mcp::outbound_credentials::v2_store::CredentialReader;
use betterlite_server_mcp::mcp::outbound_credentials::{
    InvalidatableOAuthTokenStore, OAuthTokenStore as _, SystemWallClock,
};
use betterlite_server_mcp::mcp::upstream_discovery::Lists;
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use secrecy::SecretString;

use super::redis::{UserKeyCache, UserKeyRedis};
use crate::app::mcp::core::McpCore;
use crate::app::mcp::core::credential_table::CredentialTable;
use crate::app::mcp::identity::{McpBinder, McpIdentity};
use crate::state::shared::Shared;

// get_mcp_server_by_id with no client IP, read under the registry's reload lock
pub struct RegistryServers {
    pub registry: Arc<McpRegistry>,
}

impl ServerLookup for RegistryServers {
    async fn server(&self, server_id: &str) -> Option<Arc<MCPServer>> {
        self.registry
            .servers
            .read()
            .await
            .server_by_id(server_id, None)
            .cloned()
            .map(Arc::new)
    }
}

pub type PerUserBuilder<Reader = DbCredentialReader<CredentialTable>> = PerUserStoreBuilder<
    RegistryServers,
    McpBinder,
    Reader,
    DbCredentialPersist<CredentialTable>,
    PooledTokenPost,
    UserKeyRedis,
>;

// LiteLLM's LazyPerUserOAuthTokenStore(self.get_mcp_server_by_id), the default per-user token store
pub type PerUserStore<Reader = DbCredentialReader<CredentialTable>> =
    LazyPerUserOAuthTokenStore<RegistryServers, McpBinder, PerUserBuilder<Reader>, UserKeyRedis>;

// mcp_per_user_token_cache: the legacy entries under the same user_api_key_cache keys
pub type LegacyTokenCache = MCPPerUserTokenCache<DualCacheTokenCacheBackend<UserKeyCache>>;

// the default store reads B4713's bound credential from the credential table
#[must_use]
pub fn per_user_store(
    core: &McpCore,
    identity: &McpIdentity,
    shared: &Shared,
    redis: &UserKeyRedis,
) -> PerUserStore {
    let reader = Arc::new(DbCredentialReader {
        database: core.credentials.as_deref().cloned(),
        cipher: Arc::clone(&core.registry.parts.cipher),
    });
    lazy_store(core, identity, shared, redis, reader)
}

// the refresher and persist over the credential table, the Oauth2Check post over the proxy client, and the Redis chain
#[must_use]
pub fn lazy_store<Reader>(
    core: &McpCore,
    identity: &McpIdentity,
    shared: &Shared,
    redis: &UserKeyRedis,
    reader: Arc<Reader>,
) -> PerUserStore<Reader>
where
    Reader: CredentialReader + 'static,
{
    let servers = Arc::new(RegistryServers {
        registry: Arc::clone(&core.registry),
    });
    let builder = PerUserStoreBuilder {
        server_lookup: Arc::clone(&servers),
        binding: Arc::clone(&identity.binder),
        reader,
        persist: Arc::new(DbCredentialPersist {
            database: core.credentials.as_deref().cloned(),
            cipher: Arc::clone(&core.registry.parts.cipher),
            clock: Arc::new(SystemWallClock),
        }),
        post: Arc::new(PooledTokenPost {
            client: Arc::new(shared.http.clone()),
            deadline: TOKEN_INFO_TIMEOUT,
        }),
        redis: redis.clone(),
    };
    LazyPerUserOAuthTokenStore::new(
        servers,
        Arc::clone(&identity.binder),
        builder,
        Arc::new(redis.clone()),
    )
}

// invalidate_user_oauth_token_cache's three drops: the discovery lists, the v2 chain, then the legacy cache
pub struct ServerTokenCaches {
    pub lists: Arc<Lists>,
    pub store: Arc<dyn InvalidatableOAuthTokenStore>,
    pub legacy: Arc<LegacyTokenCache>,
}

impl UserTokenCaches for ServerTokenCaches {
    type CacheError = Infallible;

    fn invalidate_discovery_lists(&self, server_id: &str) {
        self.lists.invalidate(server_id);
    }

    async fn invalidate_oauth_store(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<(), Infallible> {
        self.store.invalidate(user_id, server_id).await;
        Ok(())
    }

    async fn delete_legacy(&self, user_id: &str, server_id: &str) -> Result<(), Infallible> {
        self.legacy.delete(user_id, server_id).await;
        Ok(())
    }
}

// the resolver's authorization_code arm reads the lazy store; LiteLLM's resolver reads TokenStoreUnavailable as no token
pub struct ResolverTokens {
    pub store: Arc<PerUserStore>,
}

impl ResolverTokenStore for ResolverTokens {
    fn fetch<'store>(
        &'store self,
        user_id: &'store str,
        server_id: &'store str,
    ) -> BoxFuture<'store, Result<Option<ResolverToken>, ResolverStoreUnavailable>> {
        Box::pin(async move {
            match self.store.fetch(user_id, server_id).await {
                Ok(stored) => Ok(stored.map(|token| ResolverToken {
                    access_token: SecretString::from(token.access_token),
                    expires_at: token.expires_at,
                    scopes: token.scopes,
                })),
                Err(unavailable) => {
                    tracing::warn!(
                        "the MCP per-user OAuth token store is unavailable: {unavailable}"
                    );
                    Err(ResolverStoreUnavailable)
                }
            }
        })
    }
}
