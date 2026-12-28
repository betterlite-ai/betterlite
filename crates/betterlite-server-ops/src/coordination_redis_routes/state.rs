use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use tokio::sync::Mutex;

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
    pub config: Arc<ProxyConfigState>,
    // litellm.cache.cache is a plain RedisCache or RedisClusterCache, the cache_backend source.
    pub cache_is_redis: bool,
    // Only the standalone oracle fixture supplies a map instead of the server's live settings.
    pub environment: Arc<BTreeMap<String, String>>,
}

impl CoordinationRedisRoutesState {
    pub(super) fn secrets(&self) -> Cow<'_, LiveSecrets> {
        if let Some(secrets) = self.settings.secrets() {
            return Cow::Borrowed(secrets);
        }
        Cow::Owned(LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(Mutex::new(self.environment.as_ref().clone())),
        })
    }
}
