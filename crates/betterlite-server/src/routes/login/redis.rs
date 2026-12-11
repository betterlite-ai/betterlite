use crate::state::ServerState;
use betterlite_config::sections::login_routes::Settings;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::environment::EnvironmentLookup as _;
use betterlite_redis::redis_connection_settings::model::scalars::PassthroughValue;
use betterlite_router::redis_failure_policy::Settings as FailureSettings;
use betterlite_server_ops::coord_redis_boot::{build::env_family, error::CoordRedisError};
use std::collections::BTreeMap;
mod tests;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_server_ops::redis_cache_wiring::build::{
    RedisCacheRequest, RedisCacheWiring, RedisCacheWiringError,
};
use std::error::Error;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::timeout;

pub(super) async fn build(state: &ServerState) -> Result<Option<Arc<RedisCache>>, SetupError> {
    let settings = &state.config.sections.login_routes;
    if settings.redis.is_none() {
        return Ok(None);
    }
    if settings.required {
        return connect(state).await;
    }
    let inferred = async {
        let cache = connect(state).await.ok()??;
        cache.admin.ping(None).await.ok()?.then_some(cache)
    };
    match timeout(Duration::from_secs(2), inferred).await {
        Ok(Some(cache)) => Ok(Some(cache)),
        Ok(None) | Err(_) => {
            tracing::warn!("Inferred Redis unavailable; login codes stay in memory");
            Ok(None)
        }
    }
}

async fn connect(state: &ServerState) -> Result<Option<Arc<RedisCache>>, SetupError> {
    let settings = &state.config.sections.login_routes;
    let Some(mut overrides) = settings.redis.clone() else {
        return Ok(None);
    };
    let namespace = match overrides.passthrough.remove("namespace") {
        Some(PassthroughValue::Text(text)) => Some(text),
        Some(
            PassthroughValue::Bool(_)
            | PassthroughValue::Number(_)
            | PassthroughValue::List(_)
            | PassthroughValue::Map(_),
        )
        | None => None,
    };
    let started = Instant::now();
    let wiring = RedisCacheWiring {
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(LoginCacheEvents),
        policy: FailureSettings::from(&state.config.sections.redis_failure_policy),
        clock: Arc::new(move || started.elapsed()),
        default_ttl: 60,
        default_major_version: 7,
    };
    let family = redis_family(settings)?;
    let cache = wiring
        .build(
            RedisCacheRequest {
                overrides,
                family,
                namespace,
                redis_flush_size: None,
            },
            settings,
        )
        .await?;
    Ok(Some(Arc::new(cache)))
}

#[derive(Debug, thiserror::Error)]
pub(super) enum SetupError {
    #[error("login Redis connection failed")]
    Connection(#[from] RedisCacheWiringError),
    #[error("login Redis cluster settings are invalid")]
    Cluster(#[from] CoordRedisError),
}

fn redis_family(settings: &Settings) -> Result<RedisCacheFamily, CoordRedisError> {
    if let Some(nodes) = settings
        .redis
        .as_ref()
        .and_then(|overrides| overrides.startup_nodes.as_ref())
    {
        return Ok(if nodes.is_truthy() {
            RedisCacheFamily::Cluster
        } else {
            RedisCacheFamily::Standalone
        });
    }
    let environment = settings
        .lookup("REDIS_CLUSTER_NODES")
        .map(|text| ("REDIS_CLUSTER_NODES".to_owned(), text));
    env_family(&BTreeMap::from_iter(environment))
}
struct LoginCacheEvents;
impl ServiceHooks for LoginCacheEvents {
    fn success(&self, _event: &ServiceEvent) {}
    fn failure(&self, event: &ServiceEvent, _error: &(dyn Error + Send + Sync)) {
        tracing::warn!(operation = event.call_type, "login Redis operation failed");
    }
}
