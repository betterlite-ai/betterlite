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
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;

use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::pre_call_hook::walk::ports::EndpointPreCallHook;
use crate::proxy_logging::adapters::LimiterHookSet;
use crate::proxy_logging::adapters::limiter::hook::V3Hook;
use crate::proxy_logging::adapters::limiter::legacy::{self, LegacyLimiter};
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

pub fn register_installed_loggers(
    registry: &mut CallbackRegistry,
    limiter: Option<&LimiterHookSet<RateLimitPreCallHook>>,
    legacy: Option<&LegacyLimiter>,
) {
    if let Some(installed_v3) = limiter {
        register_logger_pair(
            registry,
            logger_identity,
            &installed_v3.callbacks.success,
            &installed_v3.callbacks.failure,
        );
    } else if let Some(installed_legacy) = legacy {
        register_logger_pair(
            registry,
            legacy::logger_identity,
            &installed_legacy.success,
            &installed_legacy.failure,
        );
    }
}

fn register_logger_pair(
    registry: &mut CallbackRegistry,
    identity: fn(&str) -> CallbackIdentity,
    success: &Arc<dyn CallbackLogger>,
    failure: &Arc<dyn CallbackLogger>,
) {
    for (phase, logger) in [("success", success), ("failure", failure)] {
        let _registration = registry.register(
            identity(phase),
            CallbackSink::Logger(Arc::clone(logger)),
            CallbackList::Callbacks,
        );
    }
}
