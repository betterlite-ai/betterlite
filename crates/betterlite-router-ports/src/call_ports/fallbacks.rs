use super::errors::{FallbackState, fallback_error, generic_from_router, retry_skip_id};
use crate::completion_ports::errors::text;
use crate::completion_ports::fallbacks::{FallbacksAdapter, FallbacksConfig};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_models::deployment_filters::OrderedDeployment;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_attempts::targets::update_kwargs_before_fallbacks;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::{GenericError, GenericFailure};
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
    slot: Arc<Mutex<Option<GenericOutcome>>>,
    failures: Arc<Mutex<FallbackState>>,
    router: Arc<ProxyRouter>,
}
impl BridgeAttempt {
    fn stash(&self, outcome: GenericOutcome) -> AsyncAnswer {
        *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
        AsyncAnswer::Response(Box::new(Json::Text(String::new())))
    }
    fn restore(&self, error: RouterError, retry_skip: Option<String>) -> GenericError {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .restore(error, retry_skip)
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
pub(super) fn stamp_retries(class: &mut ErrorClass, count: u32) {
    match class {
        ErrorClass::Authentication(details) => stamp_response(details, count),
        ErrorClass::NotFound(details) => stamp_response(details, count),
        ErrorClass::PermissionDenied(details) => stamp_response(details, count),
        ErrorClass::BadRequest(details) => stamp_response(details, count),
        ErrorClass::UnprocessableEntity(details) => stamp_response(details, count),
        ErrorClass::ContextWindowExceeded(details) => stamp_response(details, count),
        ErrorClass::ContentPolicyViolation(details) => stamp_response(details, count),
        ErrorClass::Timeout(details) => stamp_context(&mut details.context, count),
        ErrorClass::RateLimit(details) => stamp_context(&mut details.context, count),
        ErrorClass::Api(details) => stamp_context(&mut details.context, count),
        ErrorClass::ServiceUnavailable(context)
        | ErrorClass::BadGateway(context)
        | ErrorClass::InternalServer(context)
        | ErrorClass::ApiConnection(context)
        | ErrorClass::ApiResponseValidation(context)
        | ErrorClass::UnsupportedParams(context) => stamp_context(context, count),
        ErrorClass::JsonSchemaValidation(_)
        | ErrorClass::BudgetExceeded(_)
        | ErrorClass::GuardrailRaised(_)
        | ErrorClass::MidStreamFallback(_)
        | ErrorClass::Unclassified(_) => {}
    }
}
fn stamp_response<const DEFAULT: u16>(details: &mut ResponseDetails<DEFAULT>, count: u32) {
    details.max_retries = Some(count);
    details.num_retries = Some(count);
}
fn stamp_context(context: &mut ErrorContext, count: u32) {
    context.max_retries = Some(count);
    context.num_retries = Some(count);
}
#[async_trait]
impl AsyncAttempt for BridgeAttempt {
    async fn call(&self, mut request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        for key in RETRY_POP_KEYS.split_ascii_whitespace() {
            request.shift_remove(key);
        }
        let frame = self
            .failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .begin(&request, &self.router);
        let called = self.attempt.call(request);
        let outcome = match called.await {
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
        let retry_skip = retry_skip_id(&run.request);
        let state = FallbackState::new(&router, &run.request, failure.as_ref());
        let bridge = Arc::new(BridgeAttempt {
            attempt,
            slot: Arc::new(Mutex::new(None)),
            failures: Arc::new(Mutex::new(state)),
            router,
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
pub(super) fn primary_order_fallback(router: &ProxyRouter, request: &RequestMap) -> bool {
    let Some(group) = text(request, "model") else {
        return false;
    };
    let team = match request.get("metadata") {
        Some(Json::Object(metadata)) => text(metadata, "user_api_key_team_id"),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    };
    let snapshot = router.catalog_snapshot();
    let queries = router.catalog_queries(&snapshot);
    let Ok(deployments) = queries.lookup.get_model_list(Some(group), team) else {
        return false;
    };
    let mut orders = deployments.iter().filter_map(OrderedDeployment::order);
    let Some(first) = orders.next() else {
        return false;
    };
    orders.any(|order| order != first)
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
#[cfg(test)]
mod tests {
    use super::stamp_retries;
    use crate::completion_ports::tests::support::server_error;
    use betterlite_error::error::ErrorClass;
    use betterlite_error::error::details::ResponseDetails;
    #[test]
    fn retry_stamps_reach_response_and_context_fields() {
        let mut response = ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::for_provider(
            String::from("bad"),
            None,
            "",
        )));
        stamp_retries(&mut response, 1_u32);
        let ErrorClass::BadRequest(details) = response else {
            panic!("the bad request stays mapped");
        };
        assert_eq!(details.max_retries, Some(1_u32));
        assert_eq!(details.num_retries, Some(1_u32));
        let mut context = server_error();
        stamp_retries(&mut context, 1_u32);
        let ErrorClass::InternalServer(details) = context else {
            panic!("the server error stays mapped");
        };
        assert_eq!(details.max_retries, Some(1_u32));
        assert_eq!(details.num_retries, Some(1_u32));
    }
}
