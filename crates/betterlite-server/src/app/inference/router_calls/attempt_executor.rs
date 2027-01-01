use std::sync::Arc;

use async_trait::async_trait;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

use betterlite_logging::logging_failure::FailureClock as _;

use super::CallExecutors;
use crate::app::inference::attempt_logging::AttemptLogging;

mod cooled_tests;
pub(super) mod cooled_walks;

// LiteLLM's read functions write only the metadata, the call id, the response id and the provider, never the deployment's model_info
const READ_CALL_TYPES: [&str; 4] = [
    "aget_responses",
    "adelete_responses",
    "acancel_responses",
    "alist_input_items",
];

// The @client wrapper each generic call type's litellm function runs under: the attempt writes its deployment onto the request's logging object, and a failed attempt is logged on it before the router retries.
struct AttemptExecutor {
    inner: Arc<dyn GenericCallExecutor>,
    attempts: Arc<AttemptLogging>,
}

#[async_trait]
impl GenericCallExecutor for AttemptExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let Some(handle) = request.logging.clone() else {
            return self.inner.call(request).await;
        };
        let call_type = request.call_type.as_str();
        let started = if READ_CALL_TYPES.contains(&call_type) {
            self.attempts.exit.runtime.clock.now()
        } else {
            self.attempts
                .stamp(&handle, &request.args, Some(call_type))
                .map_err(|error| GenericError::from(error.class))?
        };
        let error = match self.inner.call(request).await {
            Ok(outcome) => return Ok(outcome),
            Err(error) => error,
        };
        let class = error.class();
        let headers = match &error {
            GenericError::Failed(failure) => failure.response_headers.as_deref(),
            GenericError::UnknownCallType(_) => None,
        };
        self.attempts
            .failed(&handle, &class, headers, started)
            .await;
        Err(error)
    }
}

// The call type list in lookup order; each executor runs under the attempt step, so the ones route tasks add later are wrapped without an edit.
pub(super) fn attempt_executors(
    listed: CallExecutors,
    executors: CallExecutors,
    attempts: &Arc<AttemptLogging>,
) -> CallExecutors {
    listed
        .into_iter()
        .chain(executors)
        .map(|(name, inner)| {
            let wrapped: Arc<dyn GenericCallExecutor> = Arc::new(AttemptExecutor {
                inner,
                attempts: Arc::clone(attempts),
            });
            (name, wrapped)
        })
        .collect()
}
