use std::sync::Arc;

use super::attempt::generic_attempt;
use super::ports::{GenericAttempt, MessagesAttempt};
use super::{
    GenericError, GenericOutcome, MESSAGES_ATTEMPT, PLAIN_ATTEMPT, RequestMap, RouterGeneric,
    RouterGenericParts,
};
use crate::router_call_contract::GenericCallExecutor;
use crate::router_completion::ports::CallCompaction;
use async_trait::async_trait;

// attempt_function or the plain helper, as LiteLLM binds original_function for every hop.
pub(super) fn attempt_for(
    router: &RouterGeneric,
    call_type: &str,
    executor: Arc<dyn GenericCallExecutor>,
    attempt: Option<Arc<dyn MessagesAttempt>>,
    compaction: Arc<dyn CallCompaction>,
) -> (&'static str, Arc<dyn GenericAttempt>) {
    let plain: Arc<dyn GenericAttempt> = Arc::new(PlainAttempt {
        parts: router.parts.clone(),
        executor,
        call_type: call_type.to_owned(),
        compaction,
    });
    if let Some(attempt_function) = attempt {
        let wrapped: Arc<dyn GenericAttempt> = Arc::new(WrappedAttempt {
            plain,
            attempt: attempt_function,
        });
        (MESSAGES_ATTEMPT, wrapped)
    } else {
        (PLAIN_ATTEMPT, plain)
    }
}

// _ageneric_api_call_with_fallbacks_helper: one attempt's deployment pick and provider call, through the call's compaction handle.
struct PlainAttempt {
    parts: RouterGenericParts,
    executor: Arc<dyn GenericCallExecutor>,
    call_type: String,
    compaction: Arc<dyn CallCompaction>,
}

#[async_trait]
impl GenericAttempt for PlainAttempt {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        generic_attempt(
            &self.parts,
            &self.call_type,
            &self.executor,
            self.compaction.as_ref(),
            request,
        )
        .await
    }
}

// B312's attempt wrapper: it pops the controls and runs the plain helper, which wraps a streaming answer.
struct WrappedAttempt {
    plain: Arc<dyn GenericAttempt>,
    attempt: Arc<dyn MessagesAttempt>,
}

#[async_trait]
impl GenericAttempt for WrappedAttempt {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.attempt.attempt(request, Arc::clone(&self.plain)).await
    }
}
