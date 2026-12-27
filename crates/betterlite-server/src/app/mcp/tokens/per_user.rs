mod tests;

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::oauth_token_resolution::{
    OauthBindingPort as _, UserTokenCaches, invalidate_user_token_cache,
};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::outbound_credentials::collaborators::{
    BoxFuture, OAuthToken, OAuthTokenStore, TokenStoreUnavailable,
};
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::server_record::{MCPServer, binding::BindingMode};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp::oauth_caches::MCPPerUserTokenCache;
use betterlite_server_mcp::mcp::outbound_credentials::{
    InvalidatableOAuthTokenStore, PER_USER_TOKEN_KEY_PREFIX, SystemWallClock,
    TokenStoreUnavailable as Unavailable,
    authz_code_refresher::ports::{CredentialPersist, PersistRequest, ServerLookup},
    dual_cache::DualCacheTokenCacheBackend,
    per_user_oauth_store::{
        adapters::{DbCredentialPersist, DbCredentialReader, PooledTokenPost},
        chain::PerUserStoreBuilder,
        lazy::LazyPerUserOAuthTokenStore,
    },
    v2_store::{CredentialPayload, CredentialReader},
};
use betterlite_server_mcp::mcp::server_writes::{TokenCacheError, TokenCacheInvalidation};
use betterlite_server_mcp::mcp::upstream_discovery::Lists;

use super::binding::Binding;
use super::redis::{Redis, TokenCache};
use super::resolver::bearer;
use crate::app::mcp::core::McpCore;

pub struct Credentials {
    pub stores: Option<RoutedStores>,
    pub cipher: Arc<DbCipher>,
    pub post: Arc<PooledTokenPost>,
}

impl Credentials {
    fn table(&self) -> Result<Option<McpTableStore<'_>>, Unavailable> {
        self.stores
            .as_ref()
            .map(|stores| {
                McpTableStore::new(Some(stores.client()), redis_config_change_publisher(None))
                    .map_err(|error| Unavailable {
                        detail: error.to_string(),
                    })
            })
            .transpose()
    }
}

#[async_trait]
impl CredentialReader for Credentials {
    async fn read_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<Option<CredentialPayload>, Unavailable> {
        let reader = DbCredentialReader {
            database: self.table()?,
            cipher: Arc::clone(&self.cipher),
        };
        reader.read_credential(user_id, server_id).await
    }
}

impl CredentialPersist for Credentials {
    async fn persist(&self, request: &PersistRequest<'_>) -> Result<(), Unavailable> {
        let writer = DbCredentialPersist {
            database: self.table()?,
            cipher: Arc::clone(&self.cipher),
            clock: Arc::new(SystemWallClock),
        };
        writer.persist(request).await
    }
}

struct Servers {
    registry: SharedRegistry,
    contention: AtomicUsize,
}

impl ServerLookup for Servers {
    fn server(&self, server_id: &str) -> Option<Arc<MCPServer>> {
        let Ok(registry) = self.registry.try_read() else {
            // A synchronous miss during a reload must trigger an async binding check before release.
            self.contention.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        registry
            .server_by_id(server_id, None)
            .cloned()
            .map(Arc::new)
    }
}

pub struct Caches {
    pub lists: Arc<Lists>,
    pub legacy: MCPPerUserTokenCache<DualCacheTokenCacheBackend<TokenCache>>,
    pub oauth: Arc<UserStore>,
}

pub struct UserStore {
    servers: Arc<Servers>,
    binding: Arc<Binding>,
    store: Arc<dyn InvalidatableOAuthTokenStore>,
}

type TokenLookup<'store> = BoxFuture<'store, Result<Option<OAuthToken>, TokenStoreUnavailable>>;

impl OAuthTokenStore for UserStore {
    fn fetch<'store>(
        &'store self,
        user_id: &'store str,
        server_id: &'store str,
    ) -> TokenLookup<'store> {
        Box::pin(async move {
            let before = self.servers.contention.load(Ordering::Relaxed);
            let result = self
                .store
                .fetch(user_id, server_id)
                .await
                .map_err(|_unavailable| TokenStoreUnavailable)?;
            let Some(token) = result else { return Ok(None) };
            if self.servers.contention.load(Ordering::Relaxed) != before {
                let found = self
                    .servers
                    .registry
                    .read()
                    .await
                    .server_by_id(server_id, None)
                    .cloned();
                if let Some(server) = found
                    && server
                        .fields
                        .oauth_identity_binding
                        .as_ref()
                        .is_some_and(|rule| rule.mode == BindingMode::Enforce)
                    && !self
                        .binding
                        .proof_matches(&server, user_id, token.identity_binding_proof.as_deref())
                        .await
                {
                    self.store.invalidate(user_id, server_id).await;
                    return Ok(None);
                }
            }
            Ok(Some(bearer(token)))
        })
    }
}

impl UserTokenCaches for Caches {
    type CacheError = Infallible;

    fn invalidate_discovery_lists(&self, server_id: &str) {
        self.lists.invalidate(server_id);
    }

    async fn invalidate_oauth_store(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<(), Self::CacheError> {
        self.oauth.store.invalidate(user_id, server_id).await;
        Ok(())
    }

    async fn delete_legacy(&self, user_id: &str, server_id: &str) -> Result<(), Self::CacheError> {
        self.legacy.delete(user_id, server_id).await;
        Ok(())
    }
}

impl TokenCacheInvalidation for Caches {
    async fn invalidate(&self, user_id: &str, server_id: &str) -> Result<(), TokenCacheError> {
        invalidate_user_token_cache(self, user_id, server_id).await;
        Ok(())
    }
}

pub(super) fn build<Reader: CredentialReader + 'static>(
    core: &McpCore,
    binding: &Arc<Binding>,
    credentials: &Arc<Credentials>,
    redis: &Redis,
    reader: Arc<Reader>,
) -> Arc<Caches> {
    let servers = Arc::new(Servers {
        registry: Arc::clone(&core.registry.servers),
        contention: AtomicUsize::new(0),
    });
    let builder = PerUserStoreBuilder {
        server_lookup: Arc::clone(&servers),
        binding: Arc::clone(binding),
        reader,
        persist: Arc::clone(credentials),
        post: Arc::clone(&credentials.post),
        redis: redis.clone(),
    };
    let store = LazyPerUserOAuthTokenStore::new(
        Arc::clone(&servers),
        Arc::clone(binding),
        builder,
        Arc::new(redis.clone()),
    );
    let backend = DualCacheTokenCacheBackend {
        cache: redis.cache.clone(),
        codec: redis.codec(),
        key_prefix: PER_USER_TOKEN_KEY_PREFIX,
    };
    Arc::new(Caches {
        lists: Arc::clone(&core.registry.lists),
        legacy: MCPPerUserTokenCache { backend },
        oauth: Arc::new(UserStore {
            store: Arc::new(store),
            servers,
            binding: Arc::clone(binding),
        }),
    })
}
