use super::errors::{fallback_error, generic_from_router, retry_skip_id, router_from_generic};
use crate::completion_ports::fallbacks::{AsyncWalkOptions, FallbacksAdapter, FallbacksConfig};
use crate::completion_ports::routing::generic_failure_router;
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_core::api::messages_context_clear::error::ContextManagementError;
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::targets::update_kwargs_before_fallbacks;
use betterlite_router::router_core::headers::Response;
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
struct AttemptFacts {
    passthrough: Option<PassthroughCallError>,
    headers: Option<Box<ResponseHeaders>>,
    context: Option<Box<ContextManagementError>>,
}

#[derive(Default)]
pub(crate) struct WalkErrors {
    latest: Option<AttemptFacts>,
    selected: Option<(ErrorClass, AttemptFacts)>,
    retaining: bool,
}

impl WalkErrors {
    pub(super) fn record(&mut self, error: GenericError) -> RouterError {
        let GenericError::Failed(failure) = error else {
            self.latest = None;
            return router_from_generic(error);
        };
        let mut mapped = generic_failure_router(&failure);
        let retry_after = mapped
            .response_headers
            .as_deref()
            .and_then(|headers| headers.get("retry-after"))
            .map(str::to_owned);
        if !self.retaining {
            let passthrough = if let FailureCause::Passthrough(source) = failure.cause {
                Some(source)
            } else {
                None
            };
            self.latest = Some(AttemptFacts {
                passthrough,
                headers: mapped.response_headers.take(),
                context: mapped.context.take(),
            });
        }
        // The retry engine only reads Retry-After. The selected provider headers are held separately.
        mapped.response_headers = retry_after
            .map(|value| Box::new([(String::from("retry-after"), value)].into_iter().collect()));
        mapped
    }

    pub(crate) fn select(&mut self, error: &FallbackError, retain: bool) -> bool {
        if self.retaining {
            return true;
        }
        let latest = self.latest.take();
        self.selected = match &*error {
            FallbackError::Provider(failure) => latest.map(|facts| (failure.error.clone(), facts)),
            FallbackError::Routing(_)
            | FallbackError::Timeout(_)
            | FallbackError::Backoff { .. }
            | FallbackError::InvalidField { .. }
            | FallbackError::Unsupported { .. } => None,
        };
        self.retaining = retain;
        false
    }

    pub(super) fn restore(
        &mut self,
        mut error: RouterError,
        retry_skip: Option<String>,
    ) -> GenericError {
        if let Some((_, facts)) = self
            .selected
            .take()
            .filter(|(class, _)| *class == error.class)
        {
            error.response_headers = facts.headers;
            error.context = facts.context;
            if let Some(original) = facts.passthrough {
                return GenericError::Failed(Box::new(GenericFailure {
                    cause: FailureCause::Passthrough(original),
                    failed_deployment_id: error.failed_deployment_id,
                    retry_skip_deployment_id: retry_skip,
                    response_headers: error.response_headers,
                }));
            }
        }
        generic_from_router(error, retry_skip)
    }

    pub(crate) fn finish_chain(
        errors: Option<&Mutex<Self>>,
        result: Result<Response, FallbackError>,
        original: Option<FallbackError>,
        was_retaining: bool,
    ) -> Result<Response, FallbackError> {
        let Some(failure) = original else {
            return result;
        };
        if let Some(errors) = errors {
            let mut held = errors.lock().unwrap_or_else(PoisonError::into_inner);
            held.retaining = was_retaining;
        }
        result.or(Err(failure))
    }
}

struct BridgeAttempt {
    attempt: Arc<dyn GenericAttempt>,
    slot: Mutex<Option<GenericOutcome>>,
    failures: Arc<Mutex<WalkErrors>>,
}
impl BridgeAttempt {
    fn stash(&self, outcome: GenericOutcome) -> AsyncAnswer {
        *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
        AsyncAnswer::Response(Box::new(Json::Text(String::new())))
    }
}
#[async_trait]
impl AsyncAttempt for BridgeAttempt {
    async fn call(&self, mut request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        for key in RETRY_POP_KEYS.split_ascii_whitespace() {
            request.shift_remove(key);
        }
        let outcome = match self.attempt.call(request).await {
            Ok(answer) => answer,
            Err(error) => {
                let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
                return Err(failures.record(error));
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
impl GenericFallbacksAdapter {
    pub async fn walk(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
        failure: Option<ErrorClass>,
    ) -> Result<GenericOutcome, GenericError> {
        let retry_skip = retry_skip_id(&run.request);
        let errors = Arc::new(Mutex::new(WalkErrors::default()));
        let bridge = Arc::new(BridgeAttempt {
            attempt,
            slot: Mutex::new(None),
            failures: Arc::clone(&errors),
        });
        let adapter = FallbacksAdapter {
            source: Arc::clone(&self.source),
            config: Arc::clone(&self.config),
        };
        let target = Arc::clone(&bridge);
        let walked = adapter
            .run_async(
                run,
                target,
                AsyncWalkOptions {
                    failure,
                    errors: Some(&errors),
                },
            )
            .await;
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
