use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::Number;

use super::arguments::{merge_router_defaults, text_arguments};
use super::attempts::{prepare_request, run_attempt};
use super::support::{
    bind_arguments, carry_json, generic_from_router, merge_metadata_into, retry_skip_id,
    router_from_generic, take_specific, user_message,
};
use super::types::{CallType, CallValues};
use super::{
    BlockingCall, BlockingResult, INPUT, MODEL, MODEL_GROUP, NUM_RETRIES, PROMPT,
    RouterSingleCalls, TEXT_COMPLETION,
};
use crate::call_setup::RequestMap;
use crate::router_call_contract::GenericCallExecutor;
use crate::router_call_contract::GenericRequest;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_completion::ports::{BlockingFallbacks, Routing};
use crate::router_completion::types::{
    Deployment, RouterError, Selection, SyncAnswer, SyncAttempt,
};

impl RouterSingleCalls {
    // Router's blocking calls beside chat: B306's fallback executor around B016's sync selection; text completion runs once, without the fallback executor.
    pub async fn blocking_call(
        &self,
        model: &str,
        call: BlockingCall<'_>,
        mut request: RequestMap,
    ) -> BlockingResult {
        let (kind, values) = match call {
            BlockingCall::TextCompletion(prompt) => {
                return self.text_completion(model, prompt, request).await;
            }
            BlockingCall::Embedding(input) => (CallType::EMBEDDING, CallValues::One(INPUT, input)),
            BlockingCall::ImageGeneration(prompt) => (
                CallType::IMAGE_GENERATION,
                CallValues::One(PROMPT, Json::Text(prompt.to_owned())),
            ),
        };
        bind_arguments(&mut request, model, values, kind);
        run_blocking_call(self, kind, model, request).await
    }

    // Router.text_completion: one pick, the router's defaults filled in, and one call, no retries.
    async fn text_completion(
        &self,
        model: &str,
        prompt: &str,
        mut request: RequestMap,
    ) -> BlockingResult {
        let executor = self.executors.executor(TEXT_COMPLETION)?;
        request.insert(String::from(MODEL), Json::Text(model.to_owned()));
        request.insert(String::from(PROMPT), Json::Text(prompt.to_owned()));
        let retries = text_retries(self, &request)?;
        request.insert(
            String::from(NUM_RETRIES),
            Json::Number(Number::from(retries)),
        );
        let group = JsonObject::from([(String::from(MODEL_GROUP), Json::Text(model.to_owned()))]);
        merge_metadata_into(&mut request, &group)
            .map_err(|error| generic_from_router(error, None))?;
        let deployment = choose_text(self, model, prompt, &mut request).await?;
        let params = deployment.litellm_params.clone();
        let defaults = &self.completion.settings.default_litellm_params;
        merge_router_defaults(&mut request, defaults)
            .map_err(|error| generic_from_router(error, None))?;
        let caching = self.completion.settings.cache_responses;
        let arguments = text_arguments(&params, prompt, caching, request);
        let call = GenericRequest {
            call_type: String::from(TEXT_COMPLETION),
            args: arguments,
        };
        let outcome = executor.call(call).await?;
        let body = carry_json(TEXT_COMPLETION, outcome)?;
        Ok(SyncAnswer::Response(Box::new(body)))
    }
}

fn text_retries(calls: &RouterSingleCalls, request: &RequestMap) -> Result<i64, GenericError> {
    let given = match request.get(NUM_RETRIES) {
        None | Some(Json::Null) => {
            let blocking = calls.blocking.as_ref();
            return Ok(BlockingFallbacks::num_retries(blocking));
        }
        Some(value) => value,
    };
    let retries = match given {
        Json::Number(number) => number.as_i64(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    };
    match retries {
        Some(value) => Ok(value),
        None => Err(GenericError::Failed(Box::new(GenericFailure {
            cause: FailureCause::Argument {
                key: String::from(NUM_RETRIES),
                expected: "an integer",
            },
            failed_deployment_id: None,
            retry_skip_deployment_id: None,
        }))),
    }
}

// get_available_deployment(model=model, messages=[{"role": "user", "content": prompt}], ...).
async fn choose_text(
    calls: &RouterSingleCalls,
    model: &str,
    prompt: &str,
    request: &mut RequestMap,
) -> Result<Deployment, GenericError> {
    let specific = take_specific(request).map_err(|error| generic_from_router(error, None))?;
    let messages = user_message(prompt);
    let selection = Selection(model, &messages, specific.as_deref(), request);
    let routing = calls.completion.parts.routing.as_ref();
    Routing::select_sync(routing, &selection)
        .await
        .map_err(|error| generic_from_router(error, None))
}

// Router._embedding and Router.image_generation: B306's blocking fallback executor around B016's sync selection.
pub(crate) async fn run_blocking_call(
    calls: &RouterSingleCalls,
    call: CallType,
    model: &str,
    mut request: RequestMap,
) -> Result<SyncAnswer, GenericError> {
    let executor = calls.executors.executor(call.executor)?;
    prepare_request(calls, call, model, &mut request)
        .map_err(|error| generic_from_router(error, None))?;
    let retry_skip = retry_skip_id(&request);
    let attempt: Arc<dyn SyncAttempt> = Arc::new(SyncExecutorAttempt {
        calls: calls.clone(),
        call,
        executor,
    });
    let run = calls.completion.fallback_run(request);
    let answered = BlockingFallbacks::run(calls.blocking.as_ref(), Box::new(run), attempt).await;
    answered.map_err(|error| generic_from_router(error, retry_skip))
}

pub(crate) struct SyncExecutorAttempt {
    pub(crate) calls: RouterSingleCalls,
    pub(crate) call: CallType,
    pub(crate) executor: Arc<dyn GenericCallExecutor>,
}

#[async_trait]
impl SyncAttempt for SyncExecutorAttempt {
    async fn call(&self, request: RequestMap) -> Result<SyncAnswer, RouterError> {
        let outcome = run_attempt(&self.calls, self.call, Arc::clone(&self.executor), request)
            .await
            .map_err(router_from_generic)?;
        let body = carry_json(self.call.executor, outcome).map_err(router_from_generic)?;
        Ok(SyncAnswer::Response(Box::new(body)))
    }
}
