pub mod binding;
pub mod per_user;
pub mod redis;
mod resolver;
pub mod sessions;
pub mod sso;
mod tests;

use std::sync::Arc;

use betterlite_mcp::outbound_credentials::resolver::UpstreamCredentialProvider;
use betterlite_server_mcp::mcp::oauth_sessions::store::SessionStore;
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::adapters::PooledTokenPost;
use betterlite_server_ops::cache_settings_read::route::stored_cipher;

use self::binding::Binding;
use self::per_user::{Caches, Credentials};
use self::redis::{Redis, TokenCache};
use self::sessions::SessionAccess;
use self::sso::Assertions;
use super::core::McpCore;
use super::identity::McpIdentity;
use crate::state::shared::{Shared, shared_stores};

pub struct McpTokens {
    pub binding: Arc<Binding>,
    pub credentials: Arc<Credentials>,
    pub caches: Arc<Caches>,
    pub assertions: Arc<Assertions>,
    pub sessions: Arc<SessionStore<SessionAccess>>,
    pub resolver: Arc<UpstreamCredentialProvider>,
}

impl McpTokens {
    #[must_use]
    pub fn build(core: &McpCore, identity: &McpIdentity, shared: &Shared) -> Self {
        let binding = Arc::new(Binding {
            jwks: Arc::clone(&identity.jwks),
            users: identity.callers.as_ref().ok().map(Arc::clone),
            credentials: Arc::clone(&identity.credentials),
        });
        let credentials = Arc::new(Credentials {
            stores: shared_stores(shared),
            cipher: stored_cipher(core.decryptor.cipher.settings.clone()),
            post: Arc::new(PooledTokenPost {
                client: Arc::new(shared.http.clone()),
                deadline: shared.http.limits.read_timeout,
            }),
        });
        let redis = Redis {
            startup: shared.redis.usage.clone(),
            usage: Arc::clone(&shared.cache_reinit.usage),
            cache: TokenCache(Arc::clone(&shared.cache)),
            cipher: Arc::clone(&core.decryptor),
        };
        let caches = per_user::build(
            core,
            &binding,
            &credentials,
            &redis,
            Arc::clone(&credentials),
        );
        let assertions = sso::build(core, shared, redis);
        let sessions = sessions::build(core, identity, shared, &credentials, &caches);
        let resolver = resolver::build(&shared.http, &caches, &assertions);
        Self {
            binding,
            credentials,
            caches,
            assertions,
            sessions,
            resolver,
        }
    }
}
