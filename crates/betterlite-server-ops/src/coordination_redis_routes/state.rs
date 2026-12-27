use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::Mutex;

use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;

use crate::coordination_redis_routes::audit::CoordinationRedisAudit;
use crate::coordination_redis_routes::database::GeneralSettingsRows;
use crate::coordination_redis_routes::invalidation::GeneralSettingsInvalidation;
use crate::coordination_redis_routes::probe::DisposableRedisFactory;
use crate::coordination_redis_routes::settings::CoordinationSettings;

#[derive(Clone)]
pub struct CoordinationRedisRoutesState {
    pub settings: Arc<dyn CoordinationSettings>,
    // None stands for LiteLLM's prisma_client is None: a deployment with no database.
    pub database: Option<Arc<dyn GeneralSettingsRows>>,
    pub invalidation: Arc<dyn GeneralSettingsInvalidation>,
    pub probe: Arc<dyn DisposableRedisFactory>,
    pub audit: Arc<dyn CoordinationRedisAudit>,
    pub config: Arc<Mutex<ProxyConfigState>>,
    // litellm.cache.cache is a plain RedisCache or RedisClusterCache, the cache_backend source.
    pub cache_is_redis: bool,
    pub environment: Arc<Mutex<BTreeMap<String, String>>>,
}
