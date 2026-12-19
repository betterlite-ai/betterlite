use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_poll_state::{
    cache::{PollingCache, PollingCacheError},
    store::ResponsePollingStore,
};
use redis::{Client, Cmd, FromRedisValue, RedisResult, aio::MultiplexedConnection};
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::Arc;
use tokio::sync::OnceCell;

struct RedisPollCache {
    url: SecretString,
    connection: OnceCell<MultiplexedConnection>,
}
impl RedisPollCache {
    async fn query<T>(&self, command: &Cmd) -> RedisResult<T>
    where
        T: FromRedisValue,
    {
        let mut connection = self
            .connection
            .get_or_try_init(|| async {
                Client::open(self.url.expose_secret())?
                    .get_multiplexed_async_connection()
                    .await
            })
            .await?
            .clone();
        command.query_async(&mut connection).await
    }
}
#[async_trait]
impl PollingCache for RedisPollCache {
    async fn read(&self, key: &str) -> Result<Option<Vec<u8>>, PollingCacheError> {
        self.query(redis::cmd("GET").arg(key))
            .await
            .map_err(|error| PollingCacheError::Read(error.to_string()))
    }
    async fn write(&self, key: &str, value: &str, ttl: i64) -> Result<(), PollingCacheError> {
        self.query(redis::cmd("SET").arg(key).arg(value).arg("EX").arg(ttl))
            .await
            .map_err(|error| PollingCacheError::Write(error.to_string()))
    }
    async fn delete(&self, key: &str) -> Result<i64, PollingCacheError> {
        self.query(redis::cmd("DEL").arg(key))
            .await
            .map_err(|error| PollingCacheError::Delete(error.to_string()))
    }
}

pub(crate) fn store(config: &Config) -> Arc<ResponsePollingStore> {
    let url = config
        .sections
        .routing_state_store
        .redis_url
        .as_ref()
        .or(config.sections.redis_credentials.url.as_ref());
    let cache = url.map(|value| {
        let backend: Arc<dyn PollingCache> = Arc::new(RedisPollCache {
            url: value.clone(),
            connection: OnceCell::new(),
        });
        backend
    });
    Arc::new(ResponsePollingStore {
        cache,
        ttl: config.sections.responses_poll_state.ttl,
        limits: ApiLimits::default(),
    })
}
