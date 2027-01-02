use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, TryLockError};

use async_trait::async_trait;
use betterlite_core::routes::CallType;
use betterlite_logging::logging_state::events::{
    LoggingEvent, has_run_logging, should_run_logging,
};

use super::logging::Logging;
use crate::failure_hook::lift::ModelCallDetails;
use crate::failure_hook::ports::{CallEnvironment, FailureInput, FailureLogging};
use crate::guardrails::callback_caps::errors::ProxyHookError;

pub(super) struct Refusal {
    pub(super) proxy: Arc<dyn FailureLogging>,
    pub(super) attempt: Logging,
    pub(super) claimed: AtomicBool,
}

impl Refusal {
    fn claim(&self) -> bool {
        // After cancellation only the attempt dispatch can still hold the original lock.
        let mut state = match self.attempt.try_lock() {
            Ok(held) => held,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        if !should_run_logging(&state, LoggingEvent::AsyncFailure) {
            return false;
        }
        has_run_logging(&mut state, LoggingEvent::AsyncFailure);
        has_run_logging(&mut state, LoggingEvent::SyncFailure);
        self.claimed.store(true, Ordering::Release);
        true
    }
}

#[async_trait]
impl FailureLogging for Refusal {
    async fn async_failure_handler(&self, error: &ProxyHookError, traceback: &str) {
        if self.claim() {
            self.proxy.async_failure_handler(error, traceback).await;
        }
    }

    fn failure_handler(&self, error: &ProxyHookError, traceback: &str) {
        // The proxy queues its sync callbacks only after the async dispatch finishes.
        if self.claimed.load(Ordering::Acquire) {
            self.proxy.failure_handler(error, traceback);
        }
    }

    fn details(&self) -> ModelCallDetails {
        self.proxy.details()
    }

    fn call_type(&self) -> Option<String> {
        self.proxy.call_type()
    }

    fn set_call_type(&self, call_type: CallType) {
        self.proxy.set_call_type(call_type);
    }

    fn record_input(&self, input: &FailureInput) {
        self.proxy.record_input(input);
    }

    fn mark_no_upstream_llm_call(&self) {
        self.proxy.mark_no_upstream_llm_call();
    }

    fn update_environment_variables(&self, environment: CallEnvironment) {
        self.proxy.update_environment_variables(environment);
    }

    fn has_baseline_context(&self) -> bool {
        self.proxy.has_baseline_context()
    }

    async fn invalidate_baseline_estimate(&self, reason: &str, completed: bool) {
        self.proxy
            .invalidate_baseline_estimate(reason, completed)
            .await;
    }

    async fn pre_call(&self, input: &FailureInput, api_key: &str) {
        self.proxy.pre_call(input, api_key).await;
    }

    async fn langfuse_trace_url(&self) -> Option<String> {
        self.proxy.langfuse_trace_url().await
    }
}
