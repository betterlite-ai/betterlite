pub mod per_user;
pub mod redis;
mod tests;

use std::sync::Arc;

use betterlite_server_mcp::mcp::oauth_caches::MCPPerUserTokenCache;
use betterlite_server_mcp::mcp::outbound_credentials::PER_USER_TOKEN_KEY_PREFIX;
use betterlite_server_mcp::mcp::outbound_credentials::dual_cache::DualCacheTokenCacheBackend;

use self::per_user::{PerUserStore, ServerTokenCaches, per_user_store};
use self::redis::{UserKeyCache, UserKeyRedis, token_codec};
use crate::app::mcp::core::McpCore;
use crate::app::mcp::identity::McpIdentity;
use crate::app::mcp::oauth_flows::cipher::StoredSealCipher;
use crate::state::shared::Shared;

// the outbound credential stores as one value per process, which the OAuth and route wiring borrow
pub struct McpTokens {
    pub redis: UserKeyRedis,
    pub per_user: Arc<PerUserStore>,
    pub caches: Arc<ServerTokenCaches>,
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
                store: Arc::clone(&per_user),
                legacy,
            }),
            redis,
            per_user,
        }
    }
}
