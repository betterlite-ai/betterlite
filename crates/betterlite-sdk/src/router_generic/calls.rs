use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;

use super::attempt::generic_attempt;
use super::ports::{GenericAttempt, MessagesAttempt};
use super::support::{generic_from_router, text_argument};
use super::{
    MESSAGES_ATTEMPT, METADATA_KEY, MID_STREAM_CONTROLS_KEY, MODEL, ORIGINAL_GENERIC_FUNCTION,
    PLAIN_ATTEMPT, RouterGeneric, RouterGenericParts,
};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome};
use crate::router_completion::ORIGINAL_FUNCTION;

impl RouterGeneric {
    // _ageneric_api_call_with_fallbacks: the keys every hop reads, then B310's walk over the plain attempt.
    pub async fn generic_call_with_fallbacks(
        &self,
        call_type: &str,
        executor: Arc<dyn GenericCallExecutor>,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let attempt: Arc<dyn GenericAttempt> = Arc::new(PlainAttempt {
            parts: self.parts.clone(),
            executor,
            call_type: call_type.to_owned(),
        });
        self.run_fallbacks(call_type, PLAIN_ATTEMPT, request, attempt)
            .await
    }

    // The same walk with B312's attempt function, so every hop wraps a streaming answer for mid-stream fallback.
    pub async fn generic_call_with_attempt(
        &self,
        call_type: &str,
        executor: Arc<dyn GenericCallExecutor>,
        attempt: Arc<dyn MessagesAttempt>,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let wrapped: Arc<dyn GenericAttempt> = Arc::new(WrappedAttempt {
            parts: self.parts.clone(),
            executor,
            call_type: call_type.to_owned(),
            attempt,
        });
        self.run_fallbacks(call_type, MESSAGES_ATTEMPT, request, wrapped)
            .await
    }

    // The three keys LiteLLM sets at the top of _ageneric_api_call_with_fallbacks, the controls a messages attempt needs, and the walk itself.
    async fn run_fallbacks(
        &self,
        call_type: &str,
        attempt_name: &str,
        mut request: RequestMap,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        let model = text_argument(&request, MODEL)?;
        request.insert(String::from(MODEL), Json::Text(model.clone()));
        request.insert(
            String::from(ORIGINAL_GENERIC_FUNCTION),
            Json::Text(call_type.to_owned()),
        );
        request.insert(
            String::from(ORIGINAL_FUNCTION),
            Json::Text(attempt_name.to_owned()),
        );
        if attempt_name == MESSAGES_ATTEMPT {
            let controls = self.parts.controls.controls(&request);
            request.insert(
                String::from(MID_STREAM_CONTROLS_KEY),
                Json::Object(controls),
            );
        }
        self.parts
            .fallbacks
            .update(&model, &mut request, METADATA_KEY)
            .map_err(generic_from_router)?;
        let run = self.parts.completion.fallback_run(request);
        self.parts.fallbacks.run(Box::new(run), attempt).await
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
