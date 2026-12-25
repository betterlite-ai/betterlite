use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_cache::{AuthCache, AuthCacheError, WriteOptions, WriteTtl};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_mcp::oauth_state::SealCipher as _;
use betterlite_models::decisions::Json;
use betterlite_secrets::secret_codec::{DecryptPolicy, FailureLog, FailureValue};
use betterlite_server_mcp::mcp::outbound_credentials::cache_codec::OAuthTokenCacheCodec;
use betterlite_server_mcp::mcp::outbound_credentials::dual_cache::AsyncCache;
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::chain::{
    RedisChain, RedisParts,
};
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::lazy::RedisAvailability;
use betterlite_server_mcp::mcp::outbound_credentials::refresh_coordinator::RedisTunables;
use betterlite_server_mcp::mcp::outbound_credentials::refresh_coordinator_factory::runtime_refresh_coordinator;
use betterlite_server_mcp::mcp::outbound_credentials::{
    PER_USER_TOKEN_KEY_PREFIX, RefreshCoordinator,
};

use crate::app::mcp::oauth_flows::cipher::StoredSealCipher;

const TOKEN_FIELD: &str = "mcp_per_user_token";

// decrypt_value_helper(blob, "mcp_per_user_token", exception_type="debug"): a debug line and None, so a bad blob is a miss
const TOKEN_FAILURE: DecryptPolicy = DecryptPolicy {
    log: FailureLog::Debug,
    value: FailureValue::Nothing,
};

// LiteLLM's user_api_key_cache as the token cache's AsyncCache: the codec's blob is a text value under the token key
#[derive(Clone)]
pub struct UserKeyCache {
    pub cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
}

#[async_trait]
impl AsyncCache for UserKeyCache {
    type Error = AuthCacheError;

    async fn async_get_cache(&self, key: &str) -> Result<Option<CacheValue>, AuthCacheError> {
        // the codec only writes text, so any other value under a token key reads as a miss
        Ok(match self.cache.async_get(key, false).await {
            Some(Json::Text(blob)) => Some(CacheValue::Text(blob)),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => None,
        })
    }

    async fn async_set_cache(
        &self,
        key: &str,
        value: &str,
        ttl: Option<Duration>,
    ) -> Result<(), AuthCacheError> {
        let options = WriteOptions {
            ttl: ttl.map(|lifetime| WriteTtl {
                seconds: lifetime.as_secs_f64(),
            }),
            local_only: false,
            refresh_ttl: false,
        };
        self.cache.async_set(Some(key), &value, options).await
    }

    async fn async_delete_cache(&self, key: &str) -> Result<(), AuthCacheError> {
        self.cache.async_delete_keys(&[key.to_owned()]).await
    }
}

// LiteLLM's codec: encrypt_value_helper, and the quiet decrypt_value_helper under mcp_per_user_token
#[must_use]
pub fn token_codec(cipher: &Arc<StoredSealCipher>) -> OAuthTokenCacheCodec {
    let sealing = Arc::clone(cipher);
    let opening = Arc::clone(cipher);
    OAuthTokenCacheCodec {
        encrypt: Box::new(move |plain: &str| sealing.encrypt(plain)),
        decrypt: Box::new(move |blob: &str| opening.open(blob, TOKEN_FIELD, TOKEN_FAILURE)),
    }
}

// user_api_key_cache.redis_cache with runtime_refresh_coordinator over it, looked up again on every store build
#[derive(Clone)]
pub struct UserKeyRedis {
    pub cache: UserKeyCache,
    pub cipher: Arc<StoredSealCipher>,
}

impl UserKeyRedis {
    // runtime_refresh_coordinator: the token chain and the SSO renewal each elect over user_api_key_cache.redis_cache
    #[must_use]
    pub fn refresh_coordinator<Output, Error>(
        &self,
    ) -> Option<Arc<dyn RefreshCoordinator<Output = Output, Error = Error>>>
    where
        Output: Clone + Send + 'static,
        Error: Clone + Send + 'static,
    {
        // the token keys live in the ordinary partition, whose Redis tier attach_redis_cache sets after startup
        let redis = self.cache.cache.tier(PER_USER_TOKEN_KEY_PREFIX).redis()?;
        let namespace = redis.namespace.clone();
        runtime_refresh_coordinator(Some(redis), namespace.as_deref(), &RedisTunables::default())
    }
}

impl RedisChain for UserKeyRedis {
    type Cache = UserKeyCache;

    fn parts(&self) -> Option<RedisParts<UserKeyCache>> {
        Some(RedisParts {
            coordinator: self.refresh_coordinator()?,
            cache: self.cache.clone(),
            codec: token_codec(&self.cipher),
        })
    }
}

// _redis_cache_is_available: user_api_key_cache.redis_cache is not None, asked on every use
impl RedisAvailability for UserKeyRedis {
    fn is_available(&self) -> bool {
        self.cache
            .cache
            .tier(PER_USER_TOKEN_KEY_PREFIX)
            .redis()
            .is_some()
    }
}
