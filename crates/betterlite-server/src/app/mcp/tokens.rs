pub mod per_user;
pub mod redis;
pub mod resolver;
pub mod sso;
mod tests;

use std::sync::Arc;

use betterlite_mcp::outbound_credentials::resolver::UpstreamCredentialProvider;
use betterlite_server_mcp::mcp::oauth_caches::MCPPerUserTokenCache;
use betterlite_server_mcp::mcp::outbound_credentials::PER_USER_TOKEN_KEY_PREFIX;
use betterlite_server_mcp::mcp::outbound_credentials::dual_cache::DualCacheTokenCacheBackend;

use self::per_user::{PerUserStore, ServerTokenCaches, per_user_store};
use self::redis::{UserKeyCache, UserKeyRedis, token_codec};
use self::resolver::credential_resolver;
use self::sso::{SsoAssertions, sso_assertions};
use crate::app::mcp::core::McpCore;
use crate::app::mcp::identity::McpIdentity;
use crate::app::mcp::oauth_flows::cipher::StoredSealCipher;
use crate::state::shared::Shared;

// the outbound credential stores as one value per process, which the OAuth and route wiring borrow
pub struct McpTokens {
    pub redis: UserKeyRedis,
    pub per_user: Arc<PerUserStore>,
    pub caches: Arc<ServerTokenCaches>,
    pub assertions: Arc<SsoAssertions>,
    // the one resolver every upstream client reads, so its exchanged token cache spans the process
    pub resolver: Arc<UpstreamCredentialProvider>,
}

impl McpTokens {
    #[must_use]
    pub fn build(core: &McpCore, identity: &McpIdentity, shared: &Shared) -> Self {
        let cipher = Arc::new(StoredSealCipher {
            cipher: Arc::clone(&core.registry.parts.cipher),
        });
        let cache = UserKeyCache {
            cache: Arc::clone(&shared.auth_cache),
        };
        let redis = UserKeyRedis {
            cache: cache.clone(),
            cipher: Arc::clone(&cipher),
        };
        let per_user = Arc::new(per_user_store(core, identity, shared, &redis));
        let assertions = Arc::new(sso_assertions(core, shared, &redis));
        let legacy = MCPPerUserTokenCache {
            backend: DualCacheTokenCacheBackend {
                cache,
                codec: token_codec(&cipher),
                key_prefix: PER_USER_TOKEN_KEY_PREFIX,
            },
        };
        Self {
            caches: Arc::new(ServerTokenCaches {
                lists: Arc::clone(&core.registry.lists),
                store: Arc::<PerUserStore>::clone(&per_user),
                legacy: Arc::new(legacy),
            }),
            resolver: Arc::new(credential_resolver(core, shared, &per_user, &assertions)),
            redis,
            per_user,
            assertions,
        }
    }
}
