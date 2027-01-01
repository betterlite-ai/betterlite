use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, RetryFailure, RouterError, RouterStream,
};
use betterlite_sdk::router_generic::ports::GenericAttempt;

use super::fallbacks::WalkErrors;

const RETRY_POP_KEYS: &str = "original_function fallbacks context_window_fallbacks content_policy_fallbacks model_group_retry_policy num_retries";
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
pub(super) struct BridgeAttempt {
    pub(super) attempt: Arc<dyn GenericAttempt>,
    pub(super) slot: Mutex<Option<GenericOutcome>>,
    pub(super) failures: Arc<Mutex<WalkErrors>>,
}
impl BridgeAttempt {
    fn stash(&self, outcome: GenericOutcome) -> AsyncAnswer {
        *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
        AsyncAnswer::Response(Box::new(Json::Text(String::new())))
    }
}
#[async_trait]
impl AsyncAttempt for BridgeAttempt {
    fn logging(&self) -> Option<&LoggingHandle> {
        self.attempt.logging()
    }

    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        self.call_for_retry(request)
            .await
            .map_err(RouterError::from)
    }

    async fn call_for_retry(&self, mut request: RequestMap) -> Result<AsyncAnswer, RetryFailure> {
        for key in RETRY_POP_KEYS.split_ascii_whitespace() {
            request.shift_remove(key);
        }
        let outcome = match self.attempt.call_for_retry(request).await {
            Ok(answer) => answer.outcome,
            Err(failure) => {
                let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
                let error = failures.record(failure.error);
                return Err(RetryFailure {
                    pre_routing: failure.stamps,
                    ..RetryFailure::from(error)
                });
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
