use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::ports::{Db, Env, StepError, StepFuture, StepResult};
use crate::startup_checks::database_steps::{
    self, DatabaseStepError, RedisWiringInputs, build_redis_wiring,
};
use betterlite_config::types::Config;
use betterlite_logging::logging_service_events::clock::SystemClock as EventSystemClock;
use betterlite_logging::logging_service_events::sink::TracingSink;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_ops::coord_redis_boot::attach::{
    ConfigCacheTarget, UsageAttach, UsageCacheTarget, UsageCaches,
};
use betterlite_server_ops::coord_redis_boot::env_refs::{CoordSecretLookup, ResolveContext};
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheWiring;
use serde_json::Number;
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;
struct DetachedCaches;
impl UsageCacheTarget for DetachedCaches {
    fn attach_redis(&self, _redis: Arc<RedisCache>, _default_ttl: Option<f64>) {}
}
impl ConfigCacheTarget for DetachedCaches {
    fn replace_redis(&self, _redis: Arc<RedisCache>) {}
}
pub(super) fn select_usage_redis<'a>(
    db: Option<Db<'a>>,
    cfg: &'a Config,
    env: &'a Env,
    lookup: &'a SecretLookup,
) -> StepFuture<'a, Option<Arc<RedisCache>>> {
    Box::pin(attach_usage_redis(db, cfg, env, lookup))
}
async fn attach_usage_redis<'a>(
    db: Option<Db<'a>>,
    cfg: &'a Config,
    env: &'a Env,
    lookup: &'a SecretLookup,
) -> StepResult<Option<Arc<RedisCache>>> {
    let wiring = redis_wiring(cfg).map_err(|error| StepError::new("select_usage_redis", error))?;
    let owned = Arc::new(lookup.clone());
    let secrets: &dyn CoordSecretLookup = &owned;
    let context = ResolveContext { secrets, env };
    let target = DetachedCaches;
    let attach = UsageAttach {
        caches: UsageCaches {
            spend_counter: &target,
            cli_sso: &target,
            config: &target,
            auth: &target,
        },
        default_redis_ttl: Number::from(cfg.sections.redis_cache.default_ttl).as_f64(),
    };
    let database = db.map(DatabaseHandle::client);
    database_steps::select_usage_redis(database, cfg, &context, &wiring, &attach)
        .await
        .map_err(|error| StepError::new("select_usage_redis", error))
}
pub(super) fn build_buffer_redis<'a>(
    usage_redis: Option<&'a Arc<RedisCache>>,
    cfg: &'a Config,
    env: &'a Env,
) -> StepFuture<'a, Option<Arc<RedisCache>>> {
    Box::pin(build_buffer(usage_redis, cfg, env))
}
async fn build_buffer<'a>(
    usage_redis: Option<&'a Arc<RedisCache>>,
    cfg: &'a Config,
    env: &'a Env,
) -> StepResult<Option<Arc<RedisCache>>> {
    let wiring = redis_wiring(cfg).map_err(|error| StepError::new("build_buffer_redis", error))?;
    let built = database_steps::build_buffer_redis(cfg, usage_redis, env, &wiring).await;
    built.map_err(|error| StepError::new("build_buffer_redis", error))
}
fn redis_wiring(cfg: &Config) -> Result<RedisCacheWiring, DatabaseStepError> {
    let anchor = Instant::now();
    let inputs = RedisWiringInputs {
        factory: Arc::new(LiveClientFactory::new(None)),
        sink: Arc::new(TracingSink),
        success_clock: Arc::new(EventSystemClock),
        call_ids: Arc::new(|| Uuid::new_v4().to_string()),
        breaker_clock: Arc::new(move || anchor.elapsed()),
    };
    build_redis_wiring(cfg, inputs)
}
