use super::errors::{FallbackState, Frame, fallback_error};
use crate::completion_ports::errors::integer;
use crate::completion_ports::fallbacks::{FallbacksAdapter, FallbacksConfig};
use crate::completion_ports::routing::eligibility::{
    CoolingRecorder, HealthLog, MOCK_MARKER, mark_mock_targets, set_retry_counts,
};
use crate::completion_ports::routing::route_inputs::retry_skip_id;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_core::api::messages_context_clear::error::ContextManagementError;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_attempts::targets::update_kwargs_before_fallbacks;
use betterlite_router::retry_policy::eligibility::{Availability, RetryDecision, decide};
use betterlite_router::retry_policy::policy::{RetryCounts, RetryPolicies, plan};
use betterlite_router::routing_retries::attempt::Observed;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::ports::FallbackRuns as _;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError, RouterStream, SyncAnswer, SyncAttempt,
};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks};
use betterlite_sdk::router_single_calls::ports::BlockingFallbacks;
use std::sync::{Arc, Mutex, PoisonError};
const RETRY_POP_KEYS: &str = "original_function fallbacks context_window_fallbacks content_policy_fallbacks model_group_retry_policy num_retries";
pub struct GenericFallbacksAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<FallbacksConfig>,
}
struct MarkerStream;
#[async_trait]
impl RouterStream for MarkerStream {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        Ok(None)
    }
    async fn close(&mut self) {}
    fn hidden_params(&self) -> JsonObject {
        JsonObject::new()
    }
}
struct BridgeAttempt {
    attempt: Arc<dyn GenericAttempt>,
    slot: Mutex<Option<GenericOutcome>>,
    failures: Mutex<FallbackState>,
}
impl BridgeAttempt {
    fn stash(&self, outcome: GenericOutcome) -> AsyncAnswer {
        *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
        AsyncAnswer::Response(Box::new(Json::Text(String::new())))
    }
}
pub(super) fn restore_original(
    original: GenericError,
    failed_deployment_id: Option<String>,
    retry_skip: Option<String>,
    response_headers: Option<Box<ResponseHeaders>>,
) -> GenericError {
    match original {
        GenericError::Failed(failure) => GenericError::Failed(Box::new(GenericFailure {
            cause: failure.cause,
            failed_deployment_id,
            retry_skip_deployment_id: retry_skip,
            response_headers,
        })),
        GenericError::UnknownCallType(call_type) => GenericError::UnknownCallType(call_type),
    }
}
pub(super) fn generic_from_router(error: RouterError, retry_skip: Option<String>) -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause: walked_cause(error.class, error.context),
        failed_deployment_id: error.failed_deployment_id,
        retry_skip_deployment_id: retry_skip,
        response_headers: error.response_headers,
    }))
}
fn walked_cause(class: ErrorClass, context: Option<Box<ContextManagementError>>) -> FailureCause {
    match context {
        Some(raised) => FailureCause::Context {
            class,
            error: *raised,
        },
        None => FailureCause::Class(class),
    }
}
pub(super) struct RetryBudget {
    policies: RetryPolicies,
    router_num_retries: i64,
    chains: Availability,
}
impl RetryBudget {
    pub(super) fn new(router: &ProxyRouter, config: &FallbacksConfig, run: &FallbackRun) -> Self {
        let applied = router.applied_settings();
        let count = |value: &Json| match value {
            Json::List(items) => Some(items.len()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_) => None,
        };
        Self {
            policies: applied.retry_policies(&config.policies),
            router_num_retries: applied.num_retries.unwrap_or(config.num_retries),
            chains: Availability {
                context_window_fallbacks: count(&run.context_window_fallbacks),
                content_policy_fallbacks: count(&run.content_policy_fallbacks),
                regular_fallbacks: count(&run.fallbacks),
                healthy_deployments: 0_usize,
                all_deployments: 0_usize,
            },
        }
    }
    pub(super) fn finalize(&self, router: &ProxyRouter, frame: &Frame, error: &mut RouterError) {
        let Some((first, deployment)) = frame.first else {
            return;
        };
        let planned = plan(
            RetryCounts {
                request: frame.request_num_retries,
                router: self.router_num_retries,
                deployment,
            },
            &self.policies,
            first.class,
            first.status,
            Some(&frame.model_group),
        );
        let Ok(count) = u32::try_from(planned.num_retries) else {
            return;
        };
        if planned.num_retries <= 0 {
            return;
        }
        if frame.attempts != count.saturating_add(1) {
            return;
        }
        if !planned.policy_applies {
            let last = Observed::from(&error.class);
            let snapshot = router.catalog_snapshot();
            let entries = snapshot.name_index.get(&frame.model_group);
            let all = entries.map_or(0, Vec::len);
            let mut availability = self.chains;
            availability.healthy_deployments = frame.healthy.unwrap_or(all);
            availability.all_deployments = all;
            if let RetryDecision::Stop(_) = decide(last.class, last.status, &availability) {
                return;
            }
        }
        set_retry_counts(&mut error.class, (Some(count), Some(count)));
    }
}
#[async_trait]
impl AsyncAttempt for BridgeAttempt {
    async fn call(&self, mut request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let request_num_retries = request.get("num_retries").and_then(integer);
        for key in RETRY_POP_KEYS.split_ascii_whitespace() {
            request.shift_remove(key);
        }
        let frame = {
            let mut state = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
            state.begin(&request, request_num_retries)?
        };
        request.shift_remove(MOCK_MARKER);
        let outcome = match self.attempt.call(request).await {
            Ok(answer) => answer,
            Err(error) => {
                let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
                return Err(failures.record_failed(frame, error));
            }
        };
        match outcome {
            GenericOutcome::Json(Json::Object(fields)) => {
                Ok(AsyncAnswer::Response(Box::new(Json::Object(fields))))
            }
            GenericOutcome::Json(value) => Ok(self.stash(GenericOutcome::Json(value))),
            GenericOutcome::Bytes(bytes) => Ok(self.stash(GenericOutcome::Bytes(bytes))),
            GenericOutcome::Http(reply) => Ok(self.stash(GenericOutcome::Http(reply))),
            GenericOutcome::Stream(stream) => {
                self.stash(GenericOutcome::Stream(stream));
                Ok(AsyncAnswer::Stream(Box::new(MarkerStream)))
            }
        }
    }
}
fn finish_run(
    answer: AsyncAnswer,
    stashed: Option<GenericOutcome>,
    retry_skip: Option<String>,
) -> Result<GenericOutcome, GenericError> {
    match answer {
        AsyncAnswer::Response(body) => stashed.map_or_else(|| Ok(GenericOutcome::Json(*body)), Ok),
        AsyncAnswer::Stream(marker) => {
            drop(marker);
            stashed
                .ok_or_else(|| RouterError::from("the fallback walk returned no stream"))
                .map_err(|error| generic_from_router(error, retry_skip))
        }
    }
}
fn recorded_config(config: &FallbacksConfig, health: HealthLog) -> Arc<FallbacksConfig> {
    Arc::new(FallbacksConfig {
        policies: config.policies.clone(),
        num_retries: config.num_retries,
        backoff: config.backoff,
        timeouts: config.timeouts,
        max_fallbacks: config.max_fallbacks,
        access: config.access.clone(),
        budget: config.budget.clone(),
        services: Arc::new(CoolingRecorder {
            inner: Arc::clone(&config.services),
            healthy: health,
        }),
    })
}
impl GenericFallbacksAdapter {
    pub async fn walk(
        &self,
        mut run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
        failure: Option<ErrorClass>,
    ) -> Result<GenericOutcome, GenericError> {
        let router = self.source.current()?;
        let retry_skip = retry_skip_id(&run.request);
        let state = FallbackState::new(&router, &run, failure.clone(), &self.config);
        mark_mock_targets(&mut run);
        let config = recorded_config(&self.config, Arc::clone(&state.health));
        let bridge = Arc::new(BridgeAttempt {
            attempt,
            slot: Mutex::new(None),
            failures: Mutex::new(state),
        });
        let adapter = FallbacksAdapter {
            source: Arc::clone(&self.source),
            config,
        };
        let target = Arc::clone(&bridge);
        let walked = match failure {
            None => adapter.run(run, target).await,
            Some(class) => adapter.run_after_failure(run, target, class).await,
        };
        match walked {
            Ok(answer) => {
                let mut slot = bridge.slot.lock().unwrap_or_else(PoisonError::into_inner);
                finish_run(answer, slot.take(), retry_skip)
            }
            Err(error) => {
                let locked = bridge.failures.lock();
                let mut failures = locked.unwrap_or_else(PoisonError::into_inner);
                Err(failures.restore(error, retry_skip))
            }
        }
    }
}
#[async_trait]
impl GenericFallbacks for GenericFallbacksAdapter {
    fn update(
        &self,
        model: &str,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError> {
        let router = self.source.current()?;
        update_kwargs_before_fallbacks(request, model, &router.aliases, metadata_key)
            .map_err(fallback_error)
    }
    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        self.walk(run, attempt, None).await
    }
}
pub struct BlockingFallbacksAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<FallbacksConfig>,
}
#[async_trait]
impl BlockingFallbacks for BlockingFallbacksAdapter {
    fn num_retries(&self) -> i64 {
        let current = self.source.current().ok();
        let applied = current.and_then(|router| router.applied_settings().num_retries);
        applied.unwrap_or(self.config.num_retries)
    }
    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        let _router = self.source.current()?;
        FallbacksAdapter {
            source: Arc::clone(&self.source),
            config: Arc::clone(&self.config),
        }
        .run_sync(run, attempt)
        .await
    }
}
