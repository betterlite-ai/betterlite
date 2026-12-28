use std::sync::Arc;

use async_trait::async_trait;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;
use thiserror::Error;

use crate::coord_redis_boot::build::build_usage_redis;
use crate::redis_cache_wiring::build::RedisCacheWiring;

#[derive(Debug, Error, PartialEq, Eq)]
#[error("{message}")]
pub struct ProbeFailure {
    pub message: String,
}

// The throwaway client a connection test pings and always disconnects.
#[async_trait]
pub trait DisposableRedis: Send + Sync {
    async fn ping(&self) -> Result<(), ProbeFailure>;

    async fn disconnect(&self) -> Result<(), ProbeFailure>;
}

#[async_trait]
pub trait DisposableRedisFactory: Send + Sync {
    // With the oracle feature enabled the route state carries a case map, so mounted servers borrow the probe's live lookup.
    #[cfg(any(test, feature = "testing"))]
    fn fixture_secrets(&self) -> Option<&LiveSecrets> {
        None
    }

    async fn build(
        &self,
        params: &CoordinationRedisParams,
    ) -> Result<Arc<dyn DisposableRedis>, ProbeFailure>;
}

// B8377 builds the client from the validated params; no live coordination cache is swapped.
pub struct UsageRedisProbe {
    pub wiring: Arc<RedisCacheWiring>,
    pub secrets: LiveSecrets,
}

#[async_trait]
impl DisposableRedisFactory for UsageRedisProbe {
    #[cfg(any(test, feature = "testing"))]
    fn fixture_secrets(&self) -> Option<&LiveSecrets> {
        Some(&self.secrets)
    }

    async fn build(
        &self,
        params: &CoordinationRedisParams,
    ) -> Result<Arc<dyn DisposableRedis>, ProbeFailure> {
        let cache = build_usage_redis(params, self.wiring.as_ref(), &self.secrets)
            .await
            .map_err(|error| ProbeFailure {
                message: error.client_diagnostic(),
            })?;
        Ok(Arc::new(UsageRedisConnection { cache }))
    }
}

struct UsageRedisConnection {
    cache: RedisCache,
}

#[async_trait]
impl DisposableRedis for UsageRedisConnection {
    // the ping needs a live Redis; every route test fakes DisposableRedis
    #[cfg_attr(test, mutants::skip)]
    async fn ping(&self) -> Result<(), ProbeFailure> {
        // LiteLLM ignores ping's return value: only a raised error makes the verdict unhealthy.
        self.cache
            .admin
            .ping(None)
            .await
            .map(|_healthy| ())
            .map_err(|error| ProbeFailure {
                message: error.to_string(),
            })
    }

    // the client needs a live Redis; every route test fakes DisposableRedis
    #[cfg_attr(test, mutants::skip)]
    async fn disconnect(&self) -> Result<(), ProbeFailure> {
        self.cache.admin.disconnect().await;
        Ok(())
    }
}
