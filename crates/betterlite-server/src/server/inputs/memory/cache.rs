use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::auth_cache::AuthCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::redis_failure_policy::Settings as RedisFailureSettings;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_router::redis_failure_policy::Settings as FailureSettings;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheWiring;

use super::{InMemoryError, MemoryAuthCache};
use crate::budget_services::production::counter_cache;
use crate::proxy_router::handle::RouterHandle;
use crate::routing::routing_value_store::wall_clock;
use crate::shared_ports::cache::{CacheAttachTargets, CacheRuntime, CacheRuntimeEnv};
use crate::state::shared::redis::CacheEvents;

// the response cache runtime start builds, here with no cache configured and no Redis to attach
pub(super) fn cache_runtime(
    factory: &Arc<LiveClientFactory>,
    router: &Arc<RouterHandle>,
    spend_counter: &Arc<DualCache<LocalMemoryOps>>,
    auth: &MemoryAuthCache,
) -> Result<CacheRuntime, InMemoryError> {
    let attach = CacheAttachTargets {
        spend_counter: Arc::<DualCache<LocalMemoryOps>>::clone(spend_counter),
        cli_sso: counter_cache(wall_clock())?,
        config: counter_cache(wall_clock())?,
        auth: Arc::<AuthCache<DualCache<LocalMemoryOps>>>::clone(auth),
    };
    let wiring = RedisCacheWiring {
        factory: Arc::clone(factory),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(CacheEvents(
            "the in-memory response cache's Redis call failed",
        )),
        policy: FailureSettings::from(&RedisFailureSettings::default()),
        clock: Arc::new(|| Duration::ZERO),
        default_ttl: 60,
        default_major_version: 7,
    };
    let env = CacheRuntimeEnv {
        environment: BTreeMap::new(),
        secrets: LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
        wiring: Arc::new(wiring),
        router: Arc::clone(router),
        enable_redis_auth_cache: false,
        clock: wall_clock(),
    };
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())?;
    let deps = env.semantic_deps(ProxiedClient::outbound(&Arc::new(policy))?, None);
    Ok(CacheRuntime::new(None, attach, env, deps))
}
