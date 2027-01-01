#[cfg(feature = "testing")]
use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;

use crate::coordination_redis_routes::audit::CoordinationRedisAudit;
use crate::coordination_redis_routes::database::GeneralSettingsRows;
use crate::coordination_redis_routes::invalidation::GeneralSettingsInvalidation;
use crate::coordination_redis_routes::probe::{DisposableRedisFactory, UsageRedisProbe};
use crate::coordination_redis_routes::settings::CoordinationSettings;
use crate::redis_cache_wiring::build::RedisCacheWiring;

#[derive(Clone)]
pub struct CoordinationRedisRoutesState {
    pub settings: Arc<dyn CoordinationSettings>,
    // None stands for LiteLLM's prisma_client is None: a deployment with no database.
    pub database: Option<Arc<dyn GeneralSettingsRows>>,
    pub invalidation: Arc<dyn GeneralSettingsInvalidation>,
    pub probe: Arc<dyn DisposableRedisFactory>,
    pub audit: Arc<dyn CoordinationRedisAudit>,
    pub config: Arc<ProxyConfigState>,
    // litellm.cache.cache is a plain RedisCache or RedisClusterCache, the cache_backend source.
    pub cache_is_redis: bool,
    #[cfg(not(feature = "testing"))]
    pub secrets: LiveSecrets,
    // The B1653 oracle constructs its state from a case map.
    #[cfg(feature = "testing")]
    pub environment: Arc<BTreeMap<String, String>>,
}

pub struct RedisRoutePorts {
    pub settings: Arc<dyn CoordinationSettings>,
    pub database: Option<Arc<dyn GeneralSettingsRows>>,
    pub invalidation: Arc<dyn GeneralSettingsInvalidation>,
    pub audit: Arc<dyn CoordinationRedisAudit>,
    pub config: Arc<ProxyConfigState>,
}

impl RedisRoutePorts {
    #[must_use]
    pub fn mount(
        self,
        wiring: Arc<RedisCacheWiring>,
        secrets: &LiveSecrets,
    ) -> CoordinationRedisRoutesState {
        let probe = UsageRedisProbe {
            wiring,
            secrets: secrets.clone(),
        };
        CoordinationRedisRoutesState {
            settings: self.settings,
            database: self.database,
            invalidation: self.invalidation,
            probe: Arc::new(probe),
            audit: self.audit,
            config: self.config,
            cache_is_redis: false,
            #[cfg(not(feature = "testing"))]
            secrets: secrets.clone(),
            #[cfg(feature = "testing")]
            environment: Arc::default(),
        }
    }
}
