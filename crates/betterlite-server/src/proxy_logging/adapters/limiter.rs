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
use betterlite_logging::registry::live::{LiveLoggers, registered_loggers, set_live_loggers};
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_server_guardrails::guardrail_dispatch::held_loggers::ClassLoggers;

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
use crate::proxy_logging::stream_guardrails::stream_parts;
use crate::proxy_logging::translations::error::TranslationsError;
use crate::proxy_logging::translations::stream::stream_translations;
use crate::state::ServerState;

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

struct StreamLoggers {
    success: Arc<dyn CallbackLogger>,
    guardrails: Arc<dyn LiveLoggers>,
}

impl LiveLoggers for StreamLoggers {
    fn loggers(&self) -> Vec<Arc<dyn CallbackLogger>> {
        let mut loggers = self.guardrails.loggers();
        loggers.insert(0, Arc::clone(&self.success));
        loggers
    }
}

// Both configured lists can be full. Live loggers still receive the assembled stream on success.
pub(crate) fn install_stream_fallback(state: &ServerState) -> Result<(), TranslationsError> {
    let logging = &state.shared.proxy_logging;
    let Some(set) = logging.limiter.get() else {
        return Ok(());
    };
    let callbacks = &set.callbacks;
    if !callbacks
        .release
        .shared
        .inline_success
        .load(Ordering::Acquire)
    {
        return Ok(());
    }
    let parts = stream_parts(logging).ok_or(TranslationsError::Missing)?;
    let stream = stream_translations(state, Arc::clone(&parts.pipelines.hooks.bases))?;
    let guardrails = ClassLoggers {
        classes: Arc::clone(&state.shared.guardrails.classes),
        translations: stream.registry,
        global_flags: stream.global_flags,
    };
    let source = StreamLoggers {
        success: Arc::clone(&callbacks.success),
        guardrails: Arc::new(guardrails),
    };
    let mut registry = state
        .shared
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    set_live_loggers(&mut registry, Arc::new(source));
    Ok(())
}
