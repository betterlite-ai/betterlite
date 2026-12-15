pub mod convert;
pub mod error;
pub mod hook;
pub mod loggers;
pub mod release;
pub mod shared;
pub mod stashes;

#[cfg(any(test, feature = "testing"))]
pub(crate) mod testing_fakes {
    include!("limiter/tests/testing_fakes.rs");
}

#[cfg(any(test, feature = "testing"))]
pub(crate) mod testing_support {
    include!("limiter/tests/testing_support.rs");
}

#[cfg(test)]
mod tests;

use std::sync::Arc;

use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;

use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::pre_call_hook::walk::ports::EndpointPreCallHook;
use crate::proxy_logging::adapters::limiter::hook::V3Hook;
use crate::proxy_logging::adapters::limiter::loggers::{V3FailureLogger, V3SuccessLogger};
use crate::proxy_logging::adapters::limiter::release::V3Release;
use crate::proxy_logging::adapters::limiter::shared::HookShared;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::adapters::{LimiterCallbackFactory, LimiterCallbacks};

pub struct V3LimiterCallbacks {
    batch_store: Arc<dyn BatchEnqueuedTokenStore>,
    window_size: i64,
}

impl V3LimiterCallbacks {
    #[must_use]
    pub fn new(batch_store: Arc<dyn BatchEnqueuedTokenStore>, window_size: i64) -> Self {
        Self {
            batch_store,
            window_size,
        }
    }
}

impl LimiterCallbackFactory<RateLimitPreCallHook> for V3LimiterCallbacks {
    fn build(
        &self,
        limiter: &Arc<RateLimitPreCallHook>,
        stashes: &Arc<RequestStashes>,
    ) -> LimiterCallbacks {
        let shared = Arc::new(HookShared {
            limiter: Arc::clone(limiter),
            batch_store: Arc::clone(&self.batch_store),
            window_size: self.window_size,
            stashes: Arc::clone(stashes),
        });
        let hook = Arc::new(V3Hook {
            shared: Arc::clone(&shared),
        });
        let proxy_hook: Arc<dyn ProxyCallback> = Arc::clone(&hook);
        let endpoint_hook: Arc<dyn EndpointPreCallHook> = Arc::clone(&hook);
        let success: Arc<dyn CallbackLogger> = Arc::new(V3SuccessLogger {
            shared: Arc::clone(&shared),
        });
        let failure: Arc<dyn CallbackLogger> = Arc::new(V3FailureLogger {
            shared: Arc::clone(&shared),
        });
        LimiterCallbacks {
            success,
            failure,
            proxy_hook,
            endpoint_hook,
            release: V3Release::new(Arc::clone(&shared)),
        }
    }
}
