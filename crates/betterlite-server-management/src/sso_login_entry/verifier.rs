use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cache::backend::AuthCacheTier;
use betterlite_auth::auth_cache::{AuthCache, WriteOptions, WriteTtl};
use betterlite_redis::redis_cache::RedisCache;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use thiserror::Error;

// the 10 minute window get_generic_sso_redirect_response gives the code verifier
const PKCE_VERIFIER_TTL_SECONDS: f64 = 600.0;

// the cache document LiteLLM writes: {"code_verifier": ...}, read back by B1619's token exchange
#[derive(Serialize)]
pub(super) struct VerifierPayload<'verifier> {
    pub(super) code_verifier: &'verifier str,
}

#[derive(Debug, Error)]
pub enum VerifierStoreError {
    #[error("the PKCE verifier cache write failed")]
    Write,
}

#[async_trait]
pub trait VerifierStore: Send + Sync {
    fn shared_cache(&self) -> Option<&RedisCache> {
        None
    }
    async fn store(&self, key: &str, verifier: &SecretString) -> Result<(), VerifierStoreError>;
}

// a Redis write needs a live server, so the mutation run cannot kill this body; B1618's login code cache does the same
#[async_trait]
impl VerifierStore for RedisCache {
    fn shared_cache(&self) -> Option<&RedisCache> {
        Some(self)
    }
    #[cfg_attr(test, mutants::skip)]
    async fn store(&self, key: &str, verifier: &SecretString) -> Result<(), VerifierStoreError> {
        let written = self
            .values
            .async_set_cache(
                Some(key),
                &VerifierPayload {
                    code_verifier: verifier.expose_secret(),
                },
                Some(PKCE_VERIFIER_TTL_SECONDS),
                false,
            )
            .await;
        written.map(|_stored| ()).map_err(|error| {
            tracing::error!(%error, "the PKCE verifier could not be written to the Redis usage cache");
            VerifierStoreError::Write
        })
    }
}

#[async_trait]
impl<Tier: AuthCacheTier> VerifierStore for AuthCache<Tier> {
    #[cfg_attr(test, mutants::skip)]
    async fn store(&self, key: &str, verifier: &SecretString) -> Result<(), VerifierStoreError> {
        let options = WriteOptions {
            ttl: Some(WriteTtl {
                seconds: PKCE_VERIFIER_TTL_SECONDS,
            }),
            local_only: false,
            refresh_ttl: false,
        };
        self.async_set(
            Some(key),
            &VerifierPayload {
                code_verifier: verifier.expose_secret(),
            },
            options,
        )
        .await
        .map_err(|error| {
            tracing::error!(%error, "the PKCE verifier could not be written to the user cache");
            VerifierStoreError::Write
        })
    }
}

// redis_usage_cache when the deployment has one so another pod can read the verifier, else user_api_key_cache
#[derive(Clone)]
pub struct VerifierStores {
    pub redis: Option<Arc<dyn VerifierStore>>,
    pub user: Arc<dyn VerifierStore>,
}

impl VerifierStores {
    pub async fn store(
        &self,
        key: &str,
        verifier: &SecretString,
    ) -> Result<(), VerifierStoreError> {
        match &self.redis {
            Some(redis) => redis.store(key, verifier).await,
            None => self.user.store(key, verifier).await,
        }
    }
}
