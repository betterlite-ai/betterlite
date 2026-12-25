use std::sync::Arc;

use async_trait::async_trait;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

use super::CallExecutors;
use crate::app::inference::attempt_logging::AttemptLogging;

// The @client wrapper each generic call type's litellm function runs under: the attempt writes its deployment onto the request's logging object first, and a failed attempt is logged on it before the router retries.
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
        let started = self.attempts.stamp(&handle, &request.args)?;
        let answer = self.inner.call(request).await;
        // the class and headers are read before the await, since an outcome may hold a stream that is Send but not Sync
        let failed = answer.as_ref().err().map(|error| match error {
            GenericError::UnknownCallType(_) => (plain_error(&error.to_string()), None),
            GenericError::Failed(failure) => {
                (failure.cause.class(), failure.response_headers.clone())
            }
        });
        if let Some((class, headers)) = failed {
            self.attempts
                .failed(&handle, &class, headers.as_deref(), started)
                .await;
        }
        answer
    }
}

// The call type list in lookup order, the decisions client's two first; each executor runs under the attempt step, so the ones route tasks add later are wrapped without an edit.
pub(super) fn attempt_executors(
    decisions: CallExecutors,
    executors: CallExecutors,
    attempts: &Arc<AttemptLogging>,
) -> CallExecutors {
    decisions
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
