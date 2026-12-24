pub mod legacy;
pub mod ports;
pub mod v3;

use std::sync::{Arc, OnceLock};

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::rate_limit_usage::TokenRateLimitType;
use betterlite_config::sections::rate_limiter_settings::Settings;
use betterlite_config::types::Config;
use betterlite_rate_limit::dynamic_priority::settings::PriorityPolicy;
use tokio_util::task::TaskTracker;

use self::legacy::LegacyDynamicHook;
use self::v3::DynamicHookV3;
use crate::app::callbacks::catalog::prometheus::router::LiveRouterPorts;
use crate::proxy_router::handle::RouterHandle;
use crate::state::shared::Shared;

// what both LiteLLM arms read: ProxyLogging's internal usage cache, the proxy's llm_router and the loaded settings
pub struct LimiterInputs {
    pub usage_cache: Arc<DualCache<LocalMemoryOps>>,
    pub router: Arc<RouterHandle>,
    // the installed router as each call reads it, given to update_variables once the handler is built
    pub live: Arc<LiveRouterPorts>,
    pub policy: PriorityPolicy,
    pub settings: Settings,
    pub token_type: TokenRateLimitType,
    pub tasks: TaskTracker,
}

// _in_memory_loggers for the two limiter names: each builds once per process, and the hook and the logger share it
pub struct LimiterHandlers {
    pub(crate) inputs: LimiterInputs,
    legacy: OnceLock<Arc<LegacyDynamicHook>>,
    v3: OnceLock<Arc<DynamicHookV3>>,
}

impl LimiterHandlers {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let sections = &config.sections;
        let inputs = LimiterInputs {
            usage_cache: shared.proxy_logging.internal_usage_cache(),
            router: Arc::clone(&shared.router),
            live: Arc::new(LiveRouterPorts {
                views: Arc::clone(&shared.router_views),
                counters: Arc::clone(&shared.cache),
            }),
            policy: PriorityPolicy::from_config(&sections.dynamic_rate_limit_policy),
            settings: sections.rate_limiter_settings,
            token_type: sections.rate_limit_usage.token_rate_limit_type,
            tasks: shared.http.tracker.clone(),
        };
        Self {
            inputs,
            legacy: OnceLock::new(),
            v3: OnceLock::new(),
        }
    }

    // _PROXY_DynamicRateLimitHandler, built on the first ask
    #[must_use]
    pub fn legacy(&self) -> Arc<LegacyDynamicHook> {
        let built = self.legacy.get_or_init(|| {
            let router = Arc::clone(&self.inputs.live);
            Arc::new(legacy::build(&self.inputs, router))
        });
        Arc::clone(built)
    }

    // _PROXY_DynamicRateLimitHandlerV3, built on the first ask from the hook list or the logger resolver
    #[must_use]
    pub fn v3(&self) -> Arc<DynamicHookV3> {
        let built = self.v3.get_or_init(|| {
            let router = Arc::clone(&self.inputs.live);
            Arc::new(v3::build(&self.inputs, router))
        });
        Arc::clone(built)
    }
}
