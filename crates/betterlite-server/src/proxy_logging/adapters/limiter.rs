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

#[path = "limiter/tests/support_guardrails.rs"]
mod support_guardrails;

pub(crate) mod tests;

use betterlite_logging::registry::identity::CallbackIdentity;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::live::registered_loggers;
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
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
            inline_success: AtomicBool::new(false),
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
            before_hooks: Mutex::default(),
            success,
            failure,
            proxy_hook,
            endpoint_hook,
            release: V3Release { shared },
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum LimiterLoggers<'loggers> {
    V3(&'loggers LimiterCallbacks),
    Legacy(&'loggers LegacyLimiter),
}

impl<'loggers> LimiterLoggers<'loggers> {
    pub(crate) const fn before_hooks(self) -> &'loggers Mutex<Vec<CallbackIdentity>> {
        match self {
            Self::V3(callbacks) => &callbacks.before_hooks,
            Self::Legacy(limiter) => &limiter.before_hooks,
        }
    }
}

pub(crate) fn register_phased_loggers(
    registry: &mut CallbackRegistry,
    loggers: LimiterLoggers<'_>,
) {
    // Prompt objects follow configured and router callbacks but precede the proxy hooks.
    let mut pending = loggers
        .before_hooks()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for identity in pending.drain(..) {
        let _admission =
            registry.register(identity, CallbackSink::Tracing, CallbackList::Callbacks);
    }
    drop(pending);
    match loggers {
        LimiterLoggers::V3(callbacks) => {
            let list = CallbackList::Callbacks;
            let success = logger_identity("success");
            let failure = logger_identity("failure");
            let success_sink = CallbackSink::Logger(Arc::clone(&callbacks.success));
            let _success_reg = registry.register(success, success_sink, list);
            // Capacity is checked before duplicates, so a skipped registration can still be active.
            let inline = !registered_loggers(registry, CallbackPhase::Success)
                .iter()
                .any(|logger| Arc::ptr_eq(logger, &callbacks.success));
            callbacks
                .release
                .shared
                .inline_success
                .store(inline, Ordering::Release);
            let failure_sink = CallbackSink::Logger(Arc::clone(&callbacks.failure));
            let _failure_reg = registry.register(failure, failure_sink, list);
        }
        // Both phases share one handler, so two general callbacks would count each completion twice.
        LimiterLoggers::Legacy(limiter) => {
            let success = legacy::logger_identity("success");
            let failure = legacy::logger_identity("failure");
            let success_sink = CallbackSink::Logger(Arc::clone(&limiter.success));
            let _success_reg = registry.register(success, success_sink, CallbackList::Success);
            let failure_sink = CallbackSink::Logger(Arc::clone(&limiter.failure));
            let _failure_reg = registry.register(failure, failure_sink, CallbackList::Failure);
        }
    }
}
