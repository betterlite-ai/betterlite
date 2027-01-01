use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;

use super::attempt::generic_attempt;
use super::ports::{AttemptFailure, AttemptSuccess, GenericAttempt, MessagesAttempt};
use super::{
    GenericError, GenericOutcome, MESSAGES_ATTEMPT, MID_STREAM_CONTROLS_KEY, PLAIN_ATTEMPT,
    RequestMap, RouterGenericParts,
};
use crate::call_wrapper::state::LoggingHandle;
use crate::router_call_contract::GenericCallExecutor;
use crate::router_completion::ORIGINAL_FUNCTION;
use crate::router_completion::ports::CallCompaction;
use crate::router_completion::types::AttemptScope;
use async_trait::async_trait;

// attempt_function or the plain helper, as LiteLLM binds original_function for every hop; the messages attempt carries its mid-stream controls too.
pub(super) fn attempt_for(
    plain: PlainAttempt,
    attempt: Option<Arc<dyn MessagesAttempt>>,
    request: &mut RequestMap,
) -> Arc<dyn GenericAttempt> {
    let Some(attempt_function) = attempt else {
        request.insert(
            String::from(ORIGINAL_FUNCTION),
            Json::Text(String::from(PLAIN_ATTEMPT)),
        );
        return Arc::new(plain);
    };
    request.insert(
        String::from(ORIGINAL_FUNCTION),
        Json::Text(String::from(MESSAGES_ATTEMPT)),
    );
    let controls = plain.parts.controls.controls(request);
    request.insert(
        String::from(MID_STREAM_CONTROLS_KEY),
        Json::Object(controls),
    );
    Arc::new(WrappedAttempt {
        plain: Arc::new(plain),
        attempt: attempt_function,
    })
}

// _ageneric_api_call_with_fallbacks_helper: one attempt's deployment pick and provider call, through the call's compaction handle.
pub(super) struct PlainAttempt {
    pub(super) parts: RouterGenericParts,
    pub(super) executor: Arc<dyn GenericCallExecutor>,
    pub(super) call_type: String,
    pub(super) compaction: Arc<dyn CallCompaction>,
    pub(super) scope: AttemptScope,
}

#[async_trait]
impl GenericAttempt for PlainAttempt {
    fn caller(&self) -> Option<Arc<UserAPIKeyAuth>> {
        self.scope.caller.clone()
    }

    fn logging(&self) -> Option<&LoggingHandle> {
        self.scope.logging.as_ref()
    }

    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.call_for_retry(request)
            .await
            .map(|answer| answer.outcome)
            .map_err(|failure| failure.error)
    }

    async fn call_for_retry(&self, request: RequestMap) -> Result<AttemptSuccess, AttemptFailure> {
        generic_attempt(self, request).await
    }
}

// B312's attempt wrapper: it pops the controls and runs the plain helper, which wraps a streaming answer.
struct WrappedAttempt {
    plain: Arc<dyn GenericAttempt>,
    attempt: Arc<dyn MessagesAttempt>,
}

#[async_trait]
impl GenericAttempt for WrappedAttempt {
    fn caller(&self) -> Option<Arc<UserAPIKeyAuth>> {
        self.plain.caller()
    }

    fn logging(&self) -> Option<&LoggingHandle> {
        self.plain.logging()
    }

    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.call_for_retry(request)
            .await
            .map(|answer| answer.outcome)
            .map_err(|failure| failure.error)
    }

    async fn call_for_retry(&self, request: RequestMap) -> Result<AttemptSuccess, AttemptFailure> {
        self.attempt.attempt(request, Arc::clone(&self.plain)).await
    }
}
