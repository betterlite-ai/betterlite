use std::sync::Arc;
use std::vec::IntoIter;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::Number;

use super::arguments::{merge_router_defaults, text_arguments};
use super::attempts::{prepare_request, run_attempt};
use super::ports::BlockingFallbacks;
use super::support::{
    JsonStream, bind_arguments, carry_json, generic_from_router, merge_metadata_into,
    retry_skip_id, router_from_generic, take_specific, user_message,
};
use super::types::{CallType, CallValues};
use super::{
    BlockingResult, MODEL, MODEL_GROUP, NUM_RETRIES, PROMPT, RouterSingleCalls, TEXT_COMPLETION,
};
use crate::call_setup::RequestMap;
use crate::router_call_contract::GenericRequest;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome};
use crate::router_completion::ports::Routing;
use crate::router_completion::types::{
    AttemptScope, Deployment, RouterError, RouterStream as _, Selection, SyncAnswer, SyncAttempt,
    SyncChunkStream,
};

// Router.text_completion: one pick, the router's defaults filled in, and one call, no retries.
pub(super) async fn text_completion(
    calls: &RouterSingleCalls,
    model: &str,
    prompt: &str,
    mut request: RequestMap,
) -> BlockingResult {
    let executor = calls.executors.executor(TEXT_COMPLETION)?;
    request.insert(String::from(MODEL), Json::Text(model.to_owned()));
    request.insert(String::from(PROMPT), Json::Text(prompt.to_owned()));
    let retries = text_retries(calls, &request)?;
    request.insert(
        String::from(NUM_RETRIES),
        Json::Number(Number::from(retries)),
    );
    let group = JsonObject::from([(String::from(MODEL_GROUP), Json::Text(model.to_owned()))]);
    merge_metadata_into(&mut request, &group).map_err(|error| generic_from_router(error, None))?;
    let deployment = choose_text(calls, model, prompt, &mut request).await?;
    let params = deployment.litellm_params.clone();
    let defaults = &calls.completion.settings.default_litellm_params;
    merge_router_defaults(&mut request, defaults)
        .map_err(|error| generic_from_router(error, None))?;
    let caching = calls.completion.settings.cache_responses;
    let arguments = text_arguments(&params, prompt, caching, request);
    let call = GenericRequest {
        call_type: String::from(TEXT_COMPLETION),
        args: arguments,
        logging: None,
        caller: None,
    };
    let outcome = executor.call(call).await?;
    if let GenericOutcome::Stream(stream) = outcome {
        return buffered_text(JsonStream(stream), model).await;
    }
    let body = carry_json(TEXT_COMPLETION, outcome)?;
    Ok(SyncAnswer::Response(Box::new(body)))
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
    retries.map_or_else(
        || {
            Err(GenericError::Failed(Box::new(GenericFailure {
                cause: FailureCause::Argument {
                    key: String::from(NUM_RETRIES),
                    expected: "an integer",
                },
                failed_deployment_id: None,
                retry_skip_deployment_id: None,
                response_headers: None,
            })))
        },
        Ok,
    )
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
    let selection = Selection(model, &messages, specific.as_deref(), request, None, None);
    let routing = calls.completion.parts.routing.as_ref();
    Routing::select_sync(routing, &selection)
        .await
        .map_err(|error| generic_from_router(error, None))
}

// A blocking call's main argument on the request, then B306's executor around B016's sync selection.
pub(super) async fn bind_and_run(
    calls: &RouterSingleCalls,
    model: &str,
    call: CallType,
    values: CallValues,
    mut request: RequestMap,
) -> BlockingResult {
    bind_arguments(&mut request, model, values, call);
    run_blocking_call(calls, call, model, request).await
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
    let run = calls.completion.fallback_run(request, None);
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
        // no gateway route makes a blocking call with a request state
        let scope = AttemptScope::default();
        let executor = self.executor.as_ref();
        let outcome = run_attempt(&self.calls, self.call, executor, request, &scope)
            .await
            .map_err(router_from_generic)?;
        let body = carry_json(self.call.executor, outcome).map_err(router_from_generic)?;
        Ok(SyncAnswer::Response(Box::new(body)))
    }
}

struct TextChunks {
    model: String,
    chunks: IntoIter<Json>,
    hidden: JsonObject,
}

// The blocking caller cannot poll an async provider after returning to Python.
async fn buffered_text(mut source: JsonStream, model: &str) -> BlockingResult {
    let mut chunks = Vec::new();
    let result = loop {
        match source.next_chunk().await {
            Ok(Some(chunk)) => chunks.push(chunk),
            Ok(None) => break Ok(()),
            Err(error) => break Err(generic_from_router(error, None)),
        }
    };
    let hidden = source.hidden_params();
    source.close().await;
    result?;
    Ok(SyncAnswer::Stream(Box::new(TextChunks {
        model: model.to_owned(),
        chunks: chunks.into_iter(),
        hidden,
    })))
}

impl SyncChunkStream for TextChunks {
    fn next_chunk(&mut self) -> Option<Result<Json, RouterError>> {
        self.chunks.next().map(Ok)
    }
    fn close(&mut self) {
        self.chunks = Vec::new().into_iter();
    }
    fn hidden_params(&self) -> JsonObject {
        self.hidden.clone()
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn provider(&self) -> Option<&str> {
        None
    }
}
