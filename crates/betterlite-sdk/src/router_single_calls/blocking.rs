use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::Number;

use super::RouterSingleCalls;
use super::arguments::{merge_router_defaults, text_arguments};
use super::attempts::run_blocking_call;
use super::support::{
    bind_arguments, carry_json, generic_from_router, merge_metadata_into, take_specific,
    user_message,
};
use super::types::CallType;
use super::{INPUT, MODEL, MODEL_GROUP, NUM_RETRIES, PROMPT, TEXT_COMPLETION};
use crate::call_setup::RequestMap;
use crate::router_call_contract::GenericRequest;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_completion::ports::{BlockingFallbacks, Routing};
use crate::router_completion::types::{Deployment, Selection, SyncAnswer};

impl RouterSingleCalls {
    pub async fn embedding(
        &self,
        model: &str,
        input: Json,
        mut request: RequestMap,
    ) -> Result<SyncAnswer, GenericError> {
        let call = CallType::Embedding;
        let executor = self.executors.executor(call.executor_name())?;
        bind_arguments(&mut request, model, &[(INPUT, input)], call.attempt_name());
        run_blocking_call(self, call, executor, model, request).await
    }

    pub async fn image_generation(
        &self,
        model: &str,
        prompt: &str,
        mut request: RequestMap,
    ) -> Result<SyncAnswer, GenericError> {
        let call = CallType::ImageGeneration;
        let executor = self.executors.executor(call.executor_name())?;
        let argument = Json::Text(prompt.to_owned());
        bind_arguments(
            &mut request,
            model,
            &[(PROMPT, argument)],
            call.attempt_name(),
        );
        run_blocking_call(self, call, executor, model, request).await
    }

    // Router.text_completion: one pick, the router's defaults filled in, and one call, no retries.
    pub async fn text_completion(
        &self,
        model: &str,
        prompt: &str,
        mut request: RequestMap,
    ) -> Result<SyncAnswer, GenericError> {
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
