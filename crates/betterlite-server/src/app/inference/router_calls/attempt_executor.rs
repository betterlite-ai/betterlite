use std::sync::Arc;

use async_trait::async_trait;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

use super::CallExecutors;
use crate::app::inference::attempt_logging::AttemptLogging;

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
        let started = self
            .attempts
            .stamp(&handle, &request.args)
            .map_err(|error| GenericError::from(error.class))?;
        let answer = self.inner.call(request).await;
        // the class and headers are read before the await, since an outcome may hold a stream that is Send but not Sync
        let failed = answer.as_ref().err().map(|error| {
            let headers = match error {
                GenericError::Failed(failure) => failure.response_headers.clone(),
                GenericError::UnknownCallType(_) => None,
            };
            (error.class(), headers)
        });
        if let Some((class, headers)) = failed {
            self.attempts
                .failed(&handle, &class, headers.as_deref(), started)
                .await;
        }
        answer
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
