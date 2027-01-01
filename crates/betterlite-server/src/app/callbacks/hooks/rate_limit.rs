pub mod legacy;
pub mod ports;
pub mod v3;

use std::sync::{Arc, Mutex, PoisonError};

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
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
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
    // ProxyLogging owns the v3 stashes, so the stream disconnect release reaches them
    pub stashes: Arc<RequestStashes>,
}

// _in_memory_loggers for the two limiter names: each builds once per process, and the hook and the logger share it
pub struct LimiterHandlers {
    pub(crate) inputs: LimiterInputs,
    legacy: Mutex<Option<Arc<LegacyDynamicHook>>>,
    v3: Mutex<Option<Arc<DynamicHookV3>>>,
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
            stashes: Arc::clone(&shared.proxy_logging.dynamic_stashes),
        };
        Self {
            inputs,
            legacy: Mutex::new(None),
            v3: Mutex::new(None),
        }
    }

    // _PROXY_DynamicRateLimitHandler, built on the first ask
    #[must_use]
    pub fn legacy(&self) -> Arc<LegacyDynamicHook> {
        first_build(&self.legacy, || {
            legacy::build(
                &self.inputs,
                Arc::<LiveRouterPorts>::clone(&self.inputs.live),
            )
        })
    }

    // _PROXY_DynamicRateLimitHandlerV3, built on the first ask from the hook list or the logger resolver
    #[must_use]
    pub fn v3(&self) -> Arc<DynamicHookV3> {
        first_build(&self.v3, || {
            v3::build(&self.inputs, Arc::clone(&self.inputs.live))
        })
    }
}

// the first ask builds the handler under the slot's lock, so a second ask never builds another one
fn first_build<Handler, Build>(slot: &Mutex<Option<Arc<Handler>>>, build: Build) -> Arc<Handler>
where
    Build: FnOnce() -> Handler,
{
    let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
    let handler = Arc::clone(held.get_or_insert_with(|| Arc::new(build())));
    drop(held);
    handler
}
