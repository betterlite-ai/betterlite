use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use betterlite_auth::auth_limit_inputs::deployment::DeploymentLimitCatalog;
use betterlite_rate_limit::limiter_records::ModelGroupResolver;
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;
use betterlite_rate_limit::post_call_settlement::settlement::PostCallSettlement;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;

use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;

pub const CLASS_NAME: &str = "_PROXY_MaxParallelRequestsHandler_v3";

// the limiter, its settlement dependencies and the per-request stashes every callback shares
pub struct HookShared {
    pub limiter: Arc<RateLimitPreCallHook>,
    pub batch_store: Arc<dyn BatchEnqueuedTokenStore>,
    pub window_size: i64,
    pub stashes: Arc<RequestStashes>,
    pub inline_success: AtomicBool,
}

impl HookShared {
    #[must_use]
    pub fn settlement(&self) -> PostCallSettlement<'_> {
        PostCallSettlement {
            gauges: self.limiter.assembly.gauges.as_ref(),
            adjustments: self.limiter.assembly.adjustments.as_ref(),
            batch_store: self.batch_store.as_ref(),
        }
    }
}

pub struct SharedModelGroups(pub Arc<dyn ModelGroupResolver>);

impl ModelGroupResolver for SharedModelGroups {
    fn resolve(&self, model: &str) -> Option<String> {
        self.0.resolve(model)
    }

    fn deployment_catalog(&self) -> Option<&dyn DeploymentLimitCatalog> {
        self.0.deployment_catalog()
    }
}
