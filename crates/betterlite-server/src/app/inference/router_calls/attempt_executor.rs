use std::sync::Arc;

use async_trait::async_trait;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

use super::CallExecutors;
use crate::app::inference::attempt_logging::stamp;

// The @client wrapper each generic call type's litellm function runs under: the attempt writes its deployment onto the request's logging object first.
struct AttemptExecutor {
    inner: Arc<dyn GenericCallExecutor>,
}

#[async_trait]
impl GenericCallExecutor for AttemptExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        if let Some(handle) = &request.logging {
            stamp(handle, &request.args)?;
        }
        self.inner.call(request).await
    }
}

// The call type list in lookup order, the decisions client's two first; each executor runs under the attempt step, so the ones route tasks add later are wrapped without an edit.
pub(super) fn attempt_executors(
    decisions: CallExecutors,
    executors: CallExecutors,
) -> CallExecutors {
    decisions
        .into_iter()
        .chain(executors)
        .map(|(name, inner)| {
            let wrapped: Arc<dyn GenericCallExecutor> = Arc::new(AttemptExecutor { inner });
            (name, wrapped)
        })
        .collect()
}
