pub mod queue;

mod failure;
mod precall;
mod slot;
mod success;

mod tests;

use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_logging::logging_pre_post::env::{DebugSettings, GlobalFlags};
use betterlite_logging::logging_pre_post::hooks::ApiCallLogger;
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::payload::lifecycle::LoggingLifecycle;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;

use self::slot::Slot;
use crate::api::realtime_backend_relay::relay::FAILURE_LOGGED_KEY;
use crate::api::realtime_backend_relay::source::{BackendRefusal, RealtimeFailureDispatch};
use crate::api::realtime_session_state::logging::SUCCESS_LOGGED_KEY;
use crate::api::realtime_session_state::logging::{RealtimeLogging, SessionInput, SuccessWork};

// LiteLLM's verbose and json_logs flags, its two logging globals, and the privacy decision pre_call reads.
#[derive(Clone, Copy, Debug)]
pub struct PreCallSettings {
    pub debug: DebugSettings,
    pub globals: GlobalFlags,
    pub decision: Decision,
}

impl Default for PreCallSettings {
    fn default() -> Self {
        Self {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
        }
    }
}

// What one session's logging object is built from once B1011's arealtime has written its LoggingState.
pub struct RealtimeLoggingParts {
    pub lifecycle: Arc<LoggingLifecycle>,
    pub registry: Arc<RwLock<CallbackRegistry>>,
    pub redactor: Arc<Redactor>,
    pub pre_call: PreCallSettings,
    // the input_callback loggers each frame's pre_call runs, the registered Python callbacks among them
    pub input_callbacks: Vec<Arc<dyn ApiCallLogger>>,
    pub state: LoggingState,
    pub correlation: CorrelationContext,
}

struct Inner {
    lifecycle: Arc<LoggingLifecycle>,
    registry: Arc<RwLock<CallbackRegistry>>,
    redactor: Arc<Redactor>,
    pre_call: PreCallSettings,
    input_callbacks: Vec<Arc<dyn ApiCallLogger>>,
    slot: Mutex<Slot>,
}

// One realtime call's Logging object: the session state, the relay and the success work share this handle.
#[derive(Clone)]
pub struct RealtimeLoggingObject {
    inner: Arc<Inner>,
}

impl RealtimeLoggingObject {
    #[must_use]
    pub fn new(parts: RealtimeLoggingParts) -> Self {
        Self {
            inner: Arc::new(Inner {
                lifecycle: parts.lifecycle,
                registry: parts.registry,
                redactor: parts.redactor,
                pre_call: parts.pre_call,
                input_callbacks: parts.input_callbacks,
                slot: Mutex::new(Slot::new(parts.state, parts.correlation)),
            }),
        }
    }

    #[must_use]
    pub fn take_state(&self) -> Option<LoggingState> {
        let mut held = self
            .inner
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut logging = held.state.take()?.logging;
        held.apply_writes(&mut logging);
        Some(logging)
    }

    // proxy_server.py reads both logged keys after the session, before the queued work may have run.
    #[must_use]
    pub fn detail(&self, key: &str) -> Option<Json> {
        let held = self
            .inner
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let latest = held.latest.get(key).cloned();
        let recorded = held.state.as_ref().map_or_else(
            || None,
            |state| state.logging.model_call_details.get(key).cloned(),
        );
        drop(held);
        latest.or(recorded)
    }
}

impl RealtimeLogging for RealtimeLoggingObject {
    fn pre_call(&self, input: &SessionInput<'_>, _api_key: &str) {
        let mut held = self
            .inner
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(state) = held.state.as_mut() else {
            drop(held);
            tracing::warn!(
                "the realtime session's pre-call log was skipped: a dispatch holds the state"
            );
            return;
        };
        precall::run(
            &mut state.logging,
            input,
            self.inner.pre_call,
            &self.inner.redactor,
            &self.inner.input_callbacks,
        );
        drop(held);
    }

    fn record_model_call_detail(&self, key: &str, value: Json) {
        slot::record(&self.inner.slot, key, value);
    }

    fn dispatch_success_handlers(&self, messages: &[IndexMap<String, Json>]) -> SuccessWork {
        success::work(Arc::clone(&self.inner), messages)
    }
}

impl RealtimeFailureDispatch for RealtimeLoggingObject {
    fn dispatch_failure_handlers(
        &self,
        refusal: &BackendRefusal,
        prefer_async_handlers: bool,
    ) -> SuccessWork {
        failure::work(Arc::clone(&self.inner), refusal, prefer_async_handlers)
    }
}

// A routing deadline can drop the session while a queued dispatch owns the real state.
// Cleanup still needs to see each resource claim, including writes queued during that dispatch.
pub struct Settlement<'call> {
    pub logging: &'call RealtimeLoggingObject,
    pub shared: &'call Mutex<LoggingState>,
}

impl Drop for Settlement<'_> {
    fn drop(&mut self) {
        for key in [SUCCESS_LOGGED_KEY, FAILURE_LOGGED_KEY] {
            if let Some(value) = self.logging.detail(key) {
                let mut state = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
                state.model_call_details.insert(key.to_owned(), value);
            }
        }
    }
}
