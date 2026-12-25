use std::convert::Infallible;
use std::sync::Arc;

use betterlite_auth::oauth_tokens::transport::TOKEN_INFO_TIMEOUT;
use betterlite_db::oauth_token_resolution::UserTokenCaches;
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
use betterlite_server_mcp::mcp::outbound_credentials::{
    InvalidatableOAuthTokenStore as _, SystemWallClock,
};
use betterlite_server_mcp::mcp::upstream_discovery::Lists;
use betterlite_server_ops::server_registries::mcp::McpRegistry;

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

pub type PerUserBuilder = PerUserStoreBuilder<
    RegistryServers,
    McpBinder,
    DbCredentialReader<CredentialTable>,
    DbCredentialPersist<CredentialTable>,
    PooledTokenPost,
    UserKeyRedis,
>;

// LiteLLM's LazyPerUserOAuthTokenStore(self.get_mcp_server_by_id), the default per-user token store
pub type PerUserStore =
    LazyPerUserOAuthTokenStore<RegistryServers, McpBinder, PerUserBuilder, UserKeyRedis>;

// mcp_per_user_token_cache: the legacy entries under the same user_api_key_cache keys
pub type LegacyTokenCache = MCPPerUserTokenCache<DualCacheTokenCacheBackend<UserKeyCache>>;

// the reader, refresher and persist over the credential table, the Oauth2Check post over the proxy client, and the Redis chain
#[must_use]
pub fn per_user_store(
    core: &McpCore,
    identity: &McpIdentity,
    shared: &Shared,
    redis: &UserKeyRedis,
) -> PerUserStore {
    let servers = Arc::new(RegistryServers {
        registry: Arc::clone(&core.registry),
    });
    let table = core.credentials.as_deref().cloned();
    let cipher = &core.registry.parts.cipher;
    let builder = PerUserStoreBuilder {
        server_lookup: Arc::clone(&servers),
        binding: Arc::clone(&identity.binder),
        reader: Arc::new(DbCredentialReader {
            database: table.clone(),
            cipher: Arc::clone(cipher),
        }),
        persist: Arc::new(DbCredentialPersist {
            database: table,
            cipher: Arc::clone(cipher),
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
    pub store: Arc<PerUserStore>,
    pub legacy: LegacyTokenCache,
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
