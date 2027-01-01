use std::sync::{Arc, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_error::error::class_message;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::events::{LoggingEvent, should_run_logging};
use betterlite_models::decisions::Json;
use betterlite_router::cooldown_decisions::failure::{FailureFacts, Seconds, TimeoutFacts};
use betterlite_router::cooldown_policy::failed_call::{
    CallWindow, caller_timeout, error_status, wrapped_exception,
};
use betterlite_router::cooldown_policy::service::{CooldownPolicyService, FallbackFailure};
use betterlite_router::fallback_attempts::cooldown::FallbackCooldown;
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_retries::attempt::Observed;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::ports::{CompletionTimeouts, FallbackRuns};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterChains, RouterError, SyncAnswer, SyncAttempt,
};
use chrono::{DateTime, Utc};

use super::fallback_helpers::{Answer, AttemptKind};
use super::fallback_support::{into_async, into_sync};
use super::fallbacks::{AsyncWalkOptions, BoxedRun, FallbacksAdapter, WalkResult};
use super::stream_wrapper::walk_options;

pub(crate) mod tests;

// Only the router that selected the deployment owns its cooldown cache.
pub struct LoggedFallbacks {
    pub walk: FallbacksAdapter,
    pub service: Arc<CooldownPolicyService<RoutingStateStore>>,
    pub clock: fn() -> DateTime<Utc>,
}

struct FallbackCooldowns<'run> {
    walks: &'run LoggedFallbacks,
    logging: Option<LoggingHandle>,
}

#[async_trait]
impl FallbackCooldown for FallbackCooldowns<'_> {
    async fn failed_target(&self, request: &JsonMap, error: &FallbackError) {
        let (Some(handle), FallbackError::Provider(failure)) = (&self.logging, error) else {
            return;
        };
        let Some(id) = failure.deployment_id.as_deref() else {
            return;
        };
        let timeout = {
            let state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
            if should_run_logging(&state, LoggingEvent::AsyncFailure) {
                return;
            }
            timeout_at(&state, (self.walks.clock)())
        };
        let observed = Observed::from(&failure.error);
        let message = class_message(&failure.error);
        let facts = FailureFacts {
            class: observed.class,
            status: error_status(observed.status),
            advisor_orchestration: false,
            background_response_cost_poll: false,
            wrapped_exception: wrapped_exception(&message),
            caller_timeout: timeout,
        };
        let call = FallbackFailure {
            deployment_id: Some(id),
            failure: &facts,
            exception: &message,
            original_generic_function: !matches!(
                request.get("original_generic_function"),
                None | Some(Json::Null)
            ),
            header_retry_after: failure
                .retry_after
                .and_then(|delay| u64::try_from(delay).ok())
                .map(|seconds| Seconds(Duration::from_secs(seconds).as_secs_f64())),
        };
        self.walks.trigger(&call).await;
    }
}

// The previous attempt's end_time may still be on the shared logging state.
fn timeout_at(state: &LoggingState, now: DateTime<Utc>) -> Option<TimeoutFacts> {
    let Some(Json::Object(params)) = state.model_call_details.get("litellm_params") else {
        return None;
    };
    let window = CallWindow::from_logging(state, Some(now.fixed_offset()));
    Some(caller_timeout(params, window))
}

impl LoggedFallbacks {
    async fn execute(
        &self,
        run: FallbackRun,
        kind: AttemptKind,
        options: AsyncWalkOptions,
    ) -> WalkResult<Answer> {
        let handle = match &kind {
            AttemptKind::Async(attempt) => attempt.logging(),
            AttemptKind::Sync(attempt) => attempt.logging(),
        };
        let cooldown = FallbackCooldowns {
            walks: self,
            logging: handle.cloned(),
        };
        self.walk.execute(run, kind, options, Some(&cooldown)).await
    }

    // the async walk under the caller's own options, which a generic call uses to keep its failure facts
    pub(crate) async fn run_with(
        &self,
        run: BoxedRun,
        attempt: Arc<dyn AsyncAttempt>,
        options: AsyncWalkOptions,
    ) -> WalkResult<AsyncAnswer> {
        self.execute(*run, AttemptKind::Async(attempt), options)
            .await
            .and_then(into_async)
    }

    async fn trigger(&self, call: &FallbackFailure<'_>) {
        let pending = {
            let Ok(router) = self.walk.source.current() else {
                return;
            };
            let snapshot = router.catalog_snapshot();
            let indexes = router.indexes_snapshot();
            let lookup = router.catalog_queries(&snapshot, &indexes).lookup;
            self.service.trigger_for_failed_deployment(&lookup, call)
        };
        // Keep the service's nested future out of the fallback callback's layout.
        Box::pin(pending).await;
    }
}

#[async_trait]
impl FallbackRuns for LoggedFallbacks {
    fn update(&self, model: &str, request: &mut RequestMap) -> Result<(), RouterError> {
        self.walk.update(model, request)
    }

    async fn run(&self, run: BoxedRun, attempt: Arc<dyn AsyncAttempt>) -> WalkResult<AsyncAnswer> {
        self.run_with(run, attempt, walk_options()).await
    }

    async fn run_sync(
        &self,
        run: BoxedRun,
        attempt: Arc<dyn SyncAttempt>,
    ) -> WalkResult<SyncAnswer> {
        self.execute(
            *run,
            AttemptKind::Sync(attempt),
            AsyncWalkOptions::default(),
        )
        .await
        .and_then(into_sync)
    }

    fn router_chains(&self) -> RouterChains {
        self.walk.router_chains()
    }

    fn router_timeouts(&self) -> CompletionTimeouts {
        self.walk.router_timeouts()
    }
}
