use super::errors::{
    fallback_error, generic_failure_router, generic_from_router, primary_order_fallback,
    retry_skip_id, same_failure,
};
use crate::completion_ports::fallbacks::{FallbacksAdapter, FallbacksConfig};
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_attempts::targets::update_kwargs_before_fallbacks;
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
use std::sync::atomic::{AtomicBool, Ordering};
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
struct BridgeFailure {
    original: GenericError,
    mapped: RouterError,
}
struct BridgeAttempt {
    attempt: Arc<dyn GenericAttempt>,
    slot: Arc<Mutex<Option<GenericOutcome>>>,
    failed: Arc<Mutex<Option<BridgeFailure>>>,
    primary: Arc<Mutex<Option<BridgeFailure>>>,
    primary_depth: i64,
    order_fallback: bool,
    skip_order: AtomicBool,
    ordered: AtomicBool,
}
impl BridgeAttempt {
    fn stash(&self, outcome: GenericOutcome) -> AsyncAnswer {
        *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
        AsyncAnswer::Response(Box::new(Json::Text(String::new())))
    }
    fn record_failed(&self, depth: i64, error: GenericError) -> RouterError {
        let mapped = match &error {
            GenericError::UnknownCallType(call_type) => RouterError::from(format!(
                "no executor is registered for the call type {call_type}"
            )),
            GenericError::Failed(failure) => generic_failure_router(failure),
        };
        let passthrough = matches!(
            &error,
            GenericError::Failed(failure) if matches!(&failure.cause, FailureCause::Passthrough(_))
        );
        let held = passthrough.then(|| BridgeFailure {
            original: error,
            mapped: mapped.clone(),
        });
        if depth > self.primary_depth {
            *self.failed.lock().unwrap_or_else(PoisonError::into_inner) = held;
        } else {
            self.skip_order
                .store(skips_order(&mapped.class), Ordering::SeqCst);
            *self.failed.lock().unwrap_or_else(PoisonError::into_inner) = None;
            *self.primary.lock().unwrap_or_else(PoisonError::into_inner) = held;
        }
        mapped
    }
    fn restore(&self, error: RouterError, retry_skip: Option<String>) -> GenericError {
        let mut failed = self.failed.lock().unwrap_or_else(PoisonError::into_inner);
        let fallback = failed.take();
        let mut primary = self.primary.lock().unwrap_or_else(PoisonError::into_inner);
        let origin = primary.take();
        if self.ordered.load(Ordering::SeqCst) {
            return passthrough_from_failure(error, retry_skip, fallback);
        }
        match origin {
            Some(BridgeFailure { original, mapped }) => restore_original(
                original,
                mapped.failed_deployment_id,
                retry_skip,
                mapped.response_headers,
            ),
            None => passthrough_from_failure(error, retry_skip, fallback),
        }
    }
}
fn request_depth(request: &RequestMap) -> i64 {
    match request.get("fallback_depth") {
        Some(Json::Number(number)) => number.as_i64().unwrap_or(0_i64),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => 0_i64,
    }
}
const fn skips_order(class: &ErrorClass) -> bool {
    matches!(
        class,
        ErrorClass::ContextWindowExceeded(_) | ErrorClass::ContentPolicyViolation(_)
    )
}
#[async_trait]
impl AsyncAttempt for BridgeAttempt {
    async fn call(&self, mut request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        for key in RETRY_POP_KEYS.split_ascii_whitespace() {
            request.shift_remove(key);
        }
        let depth = request_depth(&request);
        if depth <= self.primary_depth {
            *self.primary.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
        if depth > self.primary_depth
            && self.order_fallback
            && !self.skip_order.load(Ordering::SeqCst)
            && request.contains_key("_target_order")
        {
            self.ordered.store(true, Ordering::SeqCst);
        }
        let called = self.attempt.call(request);
        let outcome = match called.await {
            Ok(answer) => {
                *self.failed.lock().unwrap_or_else(PoisonError::into_inner) = None;
                answer
            }
            Err(error) => return Err(self.record_failed(depth, error)),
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
fn restore_original(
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
fn passthrough_from_failure(
    error: RouterError,
    retry_skip: Option<String>,
    recorded: Option<BridgeFailure>,
) -> GenericError {
    let Some(origin) = recorded else {
        return generic_from_router(error, retry_skip);
    };
    if !same_failure(&origin.mapped, &error) {
        return generic_from_router(error, retry_skip);
    }
    restore_original(
        origin.original,
        error.failed_deployment_id,
        retry_skip,
        error.response_headers,
    )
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
            stashed.ok_or_else(|| {
                generic_from_router(
                    RouterError::from("the fallback walk returned no stream"),
                    retry_skip,
                )
            })
        }
    }
}
impl GenericFallbacksAdapter {
    // a known failure, as a mid-stream fallback carries it, skips the hop's retries and enters its successors
    pub async fn walk(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
        failure: Option<ErrorClass>,
    ) -> Result<GenericOutcome, GenericError> {
        let router = self.source.current()?;
        let order_fallback = primary_order_fallback(&router, &run.request, failure.is_some());
        let skip_order = failure.as_ref().is_some_and(skips_order);
        let retry_skip = retry_skip_id(&run.request);
        let bridge = Arc::new(BridgeAttempt {
            attempt,
            slot: Arc::new(Mutex::new(None)),
            failed: Arc::new(Mutex::new(None)),
            primary: Arc::new(Mutex::new(None)),
            primary_depth: request_depth(&run.request),
            order_fallback,
            skip_order: AtomicBool::new(skip_order),
            ordered: AtomicBool::new(false),
        });
        let adapter = FallbacksAdapter {
            source: Arc::clone(&self.source),
            config: Arc::clone(&self.config),
        };
        let target = Arc::clone(&bridge);
        let walked = match failure {
            None => adapter.run(run, target).await,
            Some(class) => adapter.run_after_failure(run, target, class).await,
        };
        match walked {
            Ok(answer) => {
                let stashed = bridge
                    .slot
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                finish_run(answer, stashed, retry_skip)
            }
            Err(error) => Err(bridge.restore(error, retry_skip)),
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
    // text_completion fills in self.num_retries, which update_settings may have replaced; the walk reports a missing router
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
