pub(super) mod tests;

use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache, DualCacheError, cache_from_json};
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_mcp::oauth_state::SealCipher as _;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientError;
use betterlite_secrets::secret_codec::{DecryptPolicy, FailureLog, FailureValue, StoredValue};
use betterlite_server_mcp::mcp::outbound_credentials::RefreshCoordinator;
use betterlite_server_mcp::mcp::outbound_credentials::cache_codec::OAuthTokenCacheCodec;
use betterlite_server_mcp::mcp::outbound_credentials::distributed_lock::{
    CommandError, RedisCommands,
};
use betterlite_server_mcp::mcp::outbound_credentials::dual_cache::AsyncCache;
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::chain::{
    RedisChain, RedisParts,
};
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::lazy::RedisAvailability;
use betterlite_server_mcp::mcp::outbound_credentials::refresh_coordinator::RedisTunables;
use betterlite_server_mcp::mcp::outbound_credentials::refresh_coordinator_factory::runtime_refresh_coordinator;
use betterlite_server_mcp::mcp::outbound_credentials::sso_assertion_refresher::store::{
    CoordinatorFactory, RenewalCoordinator,
};
use redis::{Cmd, RedisError, Value};
use secrecy::{ExposeSecret as _, SecretString};

use crate::app::mcp::oauth_flows::cipher::StoredSealCipher;

#[derive(Clone)]
pub struct TokenCache(pub Arc<DualCache<LocalMemoryOps>>);

#[async_trait]
impl AsyncCache for TokenCache {
    type Error = DualCacheError;

    async fn async_get_cache(&self, key: &str) -> Result<Option<CacheValue>, Self::Error> {
        self.0
            .async_get_cache(key, false)
            .await
            .as_ref()
            .map(cache_from_json)
            .transpose()
    }

    async fn async_set_cache(
        &self,
        key: &str,
        value: &str,
        ttl: Option<Duration>,
    ) -> Result<(), Self::Error> {
        let options = CacheOptions {
            ttl: ttl.as_ref().map(Duration::as_secs_f64),
            local_only: false,
            refresh_ttl: false,
        };
        self.0
            .async_set_cache(key, &Json::Text(value.to_owned()), options)
            .await;
        Ok(())
    }

    async fn async_delete_cache(&self, key: &str) -> Result<(), Self::Error> {
        self.0.async_delete_cache(key).await
    }
}

struct Commands(Arc<RedisCache>);

#[async_trait]
impl RedisCommands for Commands {
    async fn run(&self, command: &Cmd) -> Result<Value, CommandError> {
        let client =
            self.0.transport.async_client().await.map_err(|error| {
                LiveClientError::Redis(RedisError::from(io::Error::other(error)))
            })?;
        client.run(command).await
    }
}

#[derive(Clone)]
pub struct Redis {
    pub startup: Option<Arc<RedisCache>>,
    pub usage: Arc<Mutex<Option<Arc<RedisCache>>>>,
    pub cache: TokenCache,
    pub cipher: Arc<StoredSealCipher>,
}

impl Redis {
    pub(super) fn codec(&self) -> OAuthTokenCacheCodec {
        let seal = Arc::clone(&self.cipher);
        let open = Arc::clone(&self.cipher);
        OAuthTokenCacheCodec {
            encrypt: Box::new(move |text| seal.encrypt(text)),
            decrypt: Box::new(move |blob| {
                let policy = DecryptPolicy {
                    log: FailureLog::Debug,
                    value: FailureValue::Nothing,
                };
                let sealed = StoredValue::<()>::Text(SecretString::from(blob));
                match open
                    .cipher
                    .decrypt_value(sealed, "mcp_per_user_token", policy)?
                {
                    StoredValue::Text(plain) => Some(plain.expose_secret().to_owned()),
                    StoredValue::Other(()) => None,
                }
            }),
        }
    }

    fn client(&self) -> Option<Arc<RedisCache>> {
        self.cache.0.redis()?;
        self.usage
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .or_else(|| self.startup.clone())
    }

    fn distributed<Output, Error>(
        &self,
    ) -> Option<Arc<dyn RefreshCoordinator<Output = Output, Error = Error>>>
    where
        Output: Clone + Send + 'static,
        Error: Clone + Send + 'static,
    {
        let client = self.client()?;
        runtime_refresh_coordinator(
            Some(Commands(Arc::clone(&client))),
            client.namespace.as_deref(),
            &RedisTunables::default(),
        )
    }
}

impl RedisChain for Redis {
    type Cache = TokenCache;

    fn parts(&self) -> Option<RedisParts<Self::Cache>> {
        Some(RedisParts {
            coordinator: self.distributed()?,
            cache: self.cache.clone(),
            codec: self.codec(),
        })
    }
}

impl RedisAvailability for Redis {
    fn is_available(&self) -> bool {
        self.client().is_some()
    }
}

impl CoordinatorFactory for Redis {
    fn coordinator(&self) -> Option<RenewalCoordinator> {
        self.distributed()
    }
}
