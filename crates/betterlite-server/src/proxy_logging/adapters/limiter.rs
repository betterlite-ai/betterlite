pub mod convert;
pub mod error;
pub mod hook;
pub mod legacy;
pub mod loggers;
pub mod release;
pub mod shared;
pub mod stashes;

#[cfg(any(test, feature = "testing"))]
#[path = "limiter/tests/testing_fakes.rs"]
pub(crate) mod testing_fakes;

#[cfg(any(test, feature = "testing"))]
#[path = "limiter/tests/testing_support.rs"]
pub(crate) mod testing_support;

mod tests;

use std::sync::Arc;

use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;

use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::pre_call_hook::walk::ports::EndpointPreCallHook;
use crate::proxy_logging::adapters::limiter::hook::V3Hook;
use crate::proxy_logging::adapters::limiter::legacy::LegacyLimiter;
use crate::proxy_logging::adapters::limiter::loggers::{
    V3FailureLogger, V3SuccessLogger, logger_identity,
};
use crate::proxy_logging::adapters::limiter::release::V3Release;
use crate::proxy_logging::adapters::limiter::shared::HookShared;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::adapters::{LimiterCallbackFactory, LimiterCallbacks};

pub struct V3LimiterCallbacks {
    pub(crate) batch_store: Arc<dyn BatchEnqueuedTokenStore>,
    pub(crate) window_size: i64,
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
        let proxy_hook: Arc<dyn ProxyCallback> = Arc::<V3Hook>::clone(&hook);
        let endpoint_hook: Arc<dyn EndpointPreCallHook> = hook;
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
            release: V3Release { shared },
        }
    }
}

pub(crate) fn register_v3_loggers(registry: &mut CallbackRegistry, callbacks: &LimiterCallbacks) {
    for (phase, logger) in [
        ("success", &callbacks.success),
        ("failure", &callbacks.failure),
    ] {
        let _registration = registry.register(
            logger_identity(phase),
            CallbackSink::Logger(Arc::clone(logger)),
            CallbackList::Callbacks,
        );
    }
}

pub(crate) fn register_legacy_loggers(registry: &mut CallbackRegistry, legacy: &LegacyLimiter) {
    // Both phases share one handler, so two general callbacks would count each completion twice.
    for (phase, logger, list) in [
        ("success", &legacy.success, CallbackList::Success),
        ("failure", &legacy.failure, CallbackList::Failure),
    ] {
        let _registration = registry.register(
            legacy::logger_identity(phase),
            CallbackSink::Logger(Arc::clone(logger)),
            list,
        );
    }
}
