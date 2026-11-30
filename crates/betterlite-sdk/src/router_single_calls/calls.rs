use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;

use super::RouterSingleCalls;
use super::arguments::priority_argument;
use super::attempts::run_async_call;
use super::support::{bind_arguments, generic_from_router, retry_skip_id, router_from_generic};
use super::types::CallType;
use super::{ADAPTER_ID, FILE, INPUT, PRIORITY, PROMPT, VOICE};
use crate::call_setup::RequestMap;
use crate::router_call_contract::GenericCallExecutor;
use crate::router_call_contract::error::GenericError;
use crate::router_completion::ports::Schedulers;
use crate::router_completion::types::{AsyncAnswer, AsyncAttempt, RouterError};

impl RouterSingleCalls {
    pub async fn aembedding(
        &self,
        model: &str,
        input: Json,
        mut request: RequestMap,
    ) -> Result<AsyncAnswer, GenericError> {
        let call = CallType::AEmbedding;
        let executor = self.executors.executor(call.executor_name())?;
        bind_arguments(&mut request, model, &[(INPUT, input)], call.attempt_name());
        run_async_call(self, call, executor, model, request).await
    }

    pub async fn aimage_generation(
        &self,
        model: &str,
        prompt: &str,
        mut request: RequestMap,
    ) -> Result<AsyncAnswer, GenericError> {
        let call = CallType::AImageGeneration;
        let executor = self.executors.executor(call.executor_name())?;
        let argument = Json::Text(prompt.to_owned());
        bind_arguments(
            &mut request,
            model,
            &[(PROMPT, argument)],
            call.attempt_name(),
        );
        run_async_call(self, call, executor, model, request).await
    }

    pub async fn atranscription(
        &self,
        model: &str,
        file: Json,
        mut request: RequestMap,
    ) -> Result<AsyncAnswer, GenericError> {
        let call = CallType::ATranscription;
        let executor = self.executors.executor(call.executor_name())?;
        bind_arguments(&mut request, model, &[(FILE, file)], call.attempt_name());
        run_async_call(self, call, executor, model, request).await
    }

    pub async fn aspeech(
        &self,
        model: &str,
        input: &str,
        voice: Option<&str>,
        mut request: RequestMap,
    ) -> Result<AsyncAnswer, GenericError> {
        let call = CallType::ASpeech;
        let executor = self.executors.executor(call.executor_name())?;
        let chosen = match voice {
            Some(name) => Json::Text(name.to_owned()),
            None => Json::Null,
        };
        let spoken = Json::Text(input.to_owned());
        bind_arguments(
            &mut request,
            model,
            &[(INPUT, spoken), (VOICE, chosen)],
            call.attempt_name(),
        );
        run_async_call(self, call, executor, model, request).await
    }

    pub async fn arerank(
        &self,
        model: &str,
        mut request: RequestMap,
    ) -> Result<AsyncAnswer, GenericError> {
        let call = CallType::ARerank;
        let executor = self.executors.executor(call.executor_name())?;
        bind_arguments(&mut request, model, &[], call.attempt_name());
        run_async_call(self, call, executor, model, request).await
    }

    pub async fn aadapter_completion(
        &self,
        model: &str,
        adapter_id: &str,
        mut request: RequestMap,
    ) -> Result<AsyncAnswer, GenericError> {
        let call = CallType::AAdapterCompletion;
        let executor = self.executors.executor(call.executor_name())?;
        let adapter = Json::Text(adapter_id.to_owned());
        bind_arguments(
            &mut request,
            model,
            &[(ADAPTER_ID, adapter)],
            call.attempt_name(),
        );
        run_async_call(self, call, executor, model, request).await
    }

    // Router.atext_completion: a priority goes to B346's queue, which re-enters this call without it.
    pub async fn atext_completion(
        &self,
        model: &str,
        prompt: &str,
        mut request: RequestMap,
    ) -> Result<AsyncAnswer, GenericError> {
        let call = CallType::ATextCompletion;
        let executor = self.executors.executor(call.executor_name())?;
        match priority_argument(&request)? {
            Some(priority) => {
                request.shift_remove(PRIORITY);
                let retry_skip = retry_skip_id(&request);
                let attempt: Arc<dyn AsyncAttempt> = Arc::new(ScheduledTextCompletion {
                    calls: self.clone(),
                    executor,
                    model: model.to_owned(),
                    prompt: prompt.to_owned(),
                });
                let scheduler = Arc::clone(&self.completion.parts.scheduler);
                let scheduled =
                    Schedulers::schedule(scheduler.as_ref(), request, priority, attempt).await;
                scheduled.map_err(|error| generic_from_router(error, retry_skip))
            }
            None => {
                let argument = Json::Text(prompt.to_owned());
                bind_arguments(
                    &mut request,
                    model,
                    &[(PROMPT, argument)],
                    call.attempt_name(),
                );
                run_async_call(self, call, executor, model, request).await
            }
        }
    }
}

// Router.atext_completion's queued re-entry: the same call again, with priority already gone.
pub(crate) struct ScheduledTextCompletion {
    pub(crate) calls: RouterSingleCalls,
    pub(crate) executor: Arc<dyn GenericCallExecutor>,
    pub(crate) model: String,
    pub(crate) prompt: String,
}

#[async_trait]
impl AsyncAttempt for ScheduledTextCompletion {
    async fn call(&self, mut request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let argument = Json::Text(self.prompt.clone());
        let call = CallType::ATextCompletion;
        bind_arguments(
            &mut request,
            &self.model,
            &[(PROMPT, argument)],
            call.attempt_name(),
        );
        run_async_call(
            &self.calls,
            call,
            Arc::clone(&self.executor),
            &self.model,
            request,
        )
        .await
        .map_err(router_from_generic)
    }
}
