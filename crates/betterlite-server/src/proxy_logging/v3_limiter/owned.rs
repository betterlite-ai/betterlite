use std::sync::Arc;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::rate_limiter_settings::Settings;
use betterlite_rate_limit::limiter_assembly::RateLimiterAssembly;
use betterlite_rate_limit::limiter_records::ModelGroupResolver;
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;

use super::{build_assembly, build_batch_store};

// _PROXY_DynamicRateLimitHandlerV3 builds its own _PROXY_MaxParallelRequestsHandler_v3 over the shared usage cache
pub struct OwnedLimiter {
    pub assembly: Arc<RateLimiterAssembly>,
    pub batch_store: Arc<dyn BatchEnqueuedTokenStore>,
}

#[must_use]
pub fn owned_limiter(
    settings: Settings,
    usage_cache: Arc<DualCache<LocalMemoryOps>>,
    model_groups: Arc<dyn ModelGroupResolver>,
) -> OwnedLimiter {
    let (assembly, mut batch_shared) = build_assembly(settings, usage_cache, model_groups);
    OwnedLimiter {
        assembly,
        batch_store: build_batch_store(&mut batch_shared),
    }
}
