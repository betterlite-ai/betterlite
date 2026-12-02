use std::sync::Arc;

use super::attempt::generic_attempt;
use super::ports::{GenericAttempt, MessagesAttempt};
use super::{
    GenericError, GenericOutcome, MESSAGES_ATTEMPT, PLAIN_ATTEMPT, RequestMap, RouterGeneric,
    RouterGenericParts,
};
use crate::router_call_contract::GenericCallExecutor;
use async_trait::async_trait;

// attempt_function or the plain helper, as LiteLLM binds original_function for every hop.
pub(super) fn attempt_for(
    router: &RouterGeneric,
    call_type: &str,
    executor: Arc<dyn GenericCallExecutor>,
    attempt: Option<Arc<dyn MessagesAttempt>>,
) -> (&'static str, Arc<dyn GenericAttempt>) {
    if let Some(attempt_function) = attempt {
        let wrapped: Arc<dyn GenericAttempt> = Arc::new(WrappedAttempt {
            parts: router.parts.clone(),
            executor,
            call_type: call_type.to_owned(),
            attempt: attempt_function,
        });
        (MESSAGES_ATTEMPT, wrapped)
    } else {
        let plain: Arc<dyn GenericAttempt> = Arc::new(PlainAttempt {
            parts: router.parts.clone(),
            executor,
            call_type: call_type.to_owned(),
        });
        (PLAIN_ATTEMPT, plain)
    }
}

// _ageneric_api_call_with_fallbacks_helper: one attempt's deployment pick and provider call.
struct PlainAttempt {
    parts: RouterGenericParts,
    executor: Arc<dyn GenericCallExecutor>,
    call_type: String,
}

#[async_trait]
impl GenericAttempt for PlainAttempt {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        generic_attempt(&self.parts, &self.call_type, &self.executor, request).await
    }
}

// B312's attempt wrapper: it pops the controls and runs the plain helper, which wraps a streaming answer.
struct WrappedAttempt {
    parts: RouterGenericParts,
    executor: Arc<dyn GenericCallExecutor>,
    call_type: String,
    attempt: Arc<dyn MessagesAttempt>,
}

#[async_trait]
impl GenericAttempt for WrappedAttempt {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        let plain: Arc<dyn GenericAttempt> = Arc::new(PlainAttempt {
            parts: self.parts.clone(),
            executor: Arc::clone(&self.executor),
            call_type: self.call_type.clone(),
        });
        self.attempt.attempt(request, plain).await
    }
}
