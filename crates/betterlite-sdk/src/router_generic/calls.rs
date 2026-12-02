use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;

use super::attempt::generic_attempt;
use super::ports::{GenericAttempt, MessagesAttempt};
use super::support::text_argument;
use super::{
    MESSAGES_ATTEMPT, METADATA_KEY, MID_STREAM_CONTROLS_KEY, MODEL, ORIGINAL_GENERIC_FUNCTION,
    PLAIN_ATTEMPT, RouterGeneric, RouterGenericParts,
};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome};
use crate::router_completion::ORIGINAL_FUNCTION;

impl RouterGeneric {
    // _ageneric_api_call_with_fallbacks: the keys every hop reads, the optional attempt, then B310's walk.
    pub async fn generic_call_with_fallbacks(
        &self,
        call_type: &str,
        executor: Arc<dyn GenericCallExecutor>,
        attempt: Option<Arc<dyn MessagesAttempt>>,
        mut request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let model = text_argument(&request, MODEL)?;
        request.insert(String::from(MODEL), Json::Text(model.clone()));
        request.insert(
            String::from(ORIGINAL_GENERIC_FUNCTION),
            Json::Text(call_type.to_owned()),
        );
        let (attempt_name, walker) = self.attempt_for(call_type, executor, attempt);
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
            .map_err(|error| GenericError::from(error.class))?;
        let run = self.parts.completion.fallback_run(request);
        self.parts.fallbacks.run(Box::new(run), walker).await
    }

    // attempt_function or the plain helper, as LiteLLM binds original_function for every hop.
    fn attempt_for(
        &self,
        call_type: &str,
        executor: Arc<dyn GenericCallExecutor>,
        attempt: Option<Arc<dyn MessagesAttempt>>,
    ) -> (&'static str, Arc<dyn GenericAttempt>) {
        match attempt {
            Some(attempt_function) => {
                let wrapped: Arc<dyn GenericAttempt> = Arc::new(WrappedAttempt {
                    parts: self.parts.clone(),
                    executor,
                    call_type: call_type.to_owned(),
                    attempt: attempt_function,
                });
                (MESSAGES_ATTEMPT, wrapped)
            }
            None => {
                let plain: Arc<dyn GenericAttempt> = Arc::new(PlainAttempt {
                    parts: self.parts.clone(),
                    executor,
                    call_type: call_type.to_owned(),
                });
                (PLAIN_ATTEMPT, plain)
            }
        }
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
