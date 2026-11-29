use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::mirror::silent_mirrors;
use super::support::{
    AttemptContext, ClientKind, content_policy_error, debug_value, finish_arguments,
    initial_hidden_params, message_list, optional_text_removed, prepare_call, provider_name,
    release_slot, stream_flag, text_field,
};
use super::types::{
    AsyncAnswer, AsyncAttempt, Deployment, DeploymentSlot, RouterError, RouterService, Selection,
    StreamTakeover,
};
use super::{
    ASYNC_ATTEMPT, CHAT_SURFACE, CountKind, INCLUDE_FALLBACK_ERRORS, RouterCompletion, SILENT_MODEL,
};
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;

pub(crate) struct RouterAsyncAttempt(pub(crate) RouterCompletion);

#[async_trait]
impl AsyncAttempt for RouterAsyncAttempt {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        self.0.acompletion_attempt(request).await
    }
}

pub(crate) struct QueuedCompletion(pub(crate) RouterCompletion);

#[async_trait]
impl AsyncAttempt for QueuedCompletion {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        self.0.run_queued(request).await
    }
}

impl RouterCompletion {
    // Router.acompletion: prompt management first, then the priority queue, then the fallback walk.
    pub async fn acompletion(&self, mut request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let parts = self.parts.as_ref();
        let model = prepare_call(&mut request, ASYNC_ATTEMPT)?;
        let stream = stream_flag(&request)?;
        request.insert(String::from("stream"), Json::Bool(stream));
        parts.fallbacks.update(&model, &mut request)?;
        let started = parts.clock.now();
        if parts.prompts.is_prompt_management_model(&model) {
            return parts.prompts.factory(request).await;
        }
        // Only an integer priority schedules the call; any other given value takes the fallback walk.
        let priority = match request.get("priority") {
            None | Some(Json::Null) => self.settings.default_priority,
            Some(Json::Number(number)) => number.as_i64(),
            Some(_) => None,
        };
        let answer = match priority {
            Some(priority) => {
                let call = Arc::new(QueuedCompletion(self.clone()));
                parts.scheduler.schedule(request, priority, call).await?
            }
            None => self.run_fallback_chain(request).await?,
        };
        parts
            .metrics
            .service_success(RouterService::ACompletion, started, parts.clock.now());
        Ok(answer)
    }

    // async_function_with_fallbacks' body here: B310 walking an attempt that runs one deployment.
    pub(crate) async fn run_fallback_chain(
        &self,
        request: RequestMap,
    ) -> Result<AsyncAnswer, RouterError> {
        let attempt: Arc<dyn AsyncAttempt> = Arc::new(RouterAsyncAttempt(self.clone()));
        let run = self.fallback_run(request);
        self.parts.fallbacks.run(Box::new(run), attempt).await
    }

    // The queued call never reads a priority again, so a default_priority cannot send it round the queue.
    pub(crate) async fn run_queued(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let started = self.parts.clock.now();
        let answer = self.run_fallback_chain(request).await?;
        self.parts.metrics.service_success(
            RouterService::ACompletion,
            started,
            self.parts.clock.now(),
        );
        Ok(answer)
    }

    // _acompletion's deployment pick over the group, with its service hook and the effort drop.
    async fn begin_attempt(&self, mut request: RequestMap) -> Result<AttemptContext, RouterError> {
        let parts = self.parts.as_ref();
        let (group, messages, stream_request, specific) = attempt_request(&mut request)?;
        let selection = Selection(&group, &messages, specific.as_deref(), &request);
        let started = parts.clock.now();
        let deployment = match parts.routing.select(&selection).await {
            Ok(deployment) => deployment,
            Err(error) => return Err(self.attempt_error(error, None, None, &request)),
        };
        parts
            .reasoning
            .drop_effort(&deployment, &group, &mut request);
        let metrics = parts.metrics.as_ref();
        let service = RouterService::AsyncGetAvailableDeployment;
        metrics.service_success(service, started, parts.clock.now());
        metrics.track_deployment(&deployment);
        Ok(AttemptContext {
            group,
            messages,
            stream_request,
            deployment,
            request,
            model_name: None,
        })
    }

    // Router._acompletion: one attempt, from the deployment pick to the error stamps.
    pub async fn acompletion_attempt(
        &self,
        request: RequestMap,
    ) -> Result<AsyncAnswer, RouterError> {
        let mut context = self.begin_attempt(request).await?;
        match self.complete_attempt(&mut context).await {
            Ok(answer) => Ok(answer),
            Err(error) => {
                let deployment = Some(&context.deployment);
                let model_name = context.model_name.as_deref();
                Err(self.attempt_error(error, deployment, model_name, &context.request))
            }
        }
    }

    async fn complete_attempt(
        &self,
        context: &mut AttemptContext,
    ) -> Result<AsyncAnswer, RouterError> {
        let parts = self.parts.as_ref();
        let (arguments, slot) = self.attempt_arguments(context).await?;
        if let Err(error) = parts
            .routing
            .check(&context.deployment, &context.request)
            .await
        {
            release_slot(slot);
            return Err(error);
        }
        let outcome = match parts.async_target.call(arguments, None).await {
            Ok(outcome) => outcome,
            Err(error) => {
                release_slot(slot);
                return Err(RouterError::from(error));
            }
        };
        self.finish_outcome(context, slot, outcome)
    }

    // The three shapes a provider answer takes, each releasing or handing on the deployment slot.
    fn finish_outcome(
        &self,
        context: &AttemptContext,
        slot: Option<Box<dyn DeploymentSlot>>,
        outcome: CallOutcome,
    ) -> Result<AsyncAnswer, RouterError> {
        let parts = self.parts.as_ref();
        let model_name = context.model_name.clone().unwrap_or_default();
        match outcome {
            CallOutcome::Response(response) => {
                release_slot(slot);
                if parts
                    .routing
                    .blocks(&context.group, &response, &context.request)
                {
                    return Err(content_policy_error(&context.group));
                }
                self.record_count(&model_name, CountKind::Success);
                Ok(AsyncAnswer::Response(Box::new(response)))
            }
            CallOutcome::ChatStream(stream) => {
                self.record_count(&model_name, CountKind::Success);
                let hidden = initial_hidden_params(&context.deployment);
                let provider = provider_name(&context.deployment.litellm_params, &model_name);
                let takeover = StreamTakeover {
                    hidden,
                    provider,
                    messages: context.messages.clone(),
                    run: self.fallback_run(context.stream_request.clone()),
                    stream,
                    model: model_name,
                    slot,
                };
                Ok(AsyncAnswer::Stream(parts.streams.wrap(Box::new(takeover))))
            }
            CallOutcome::ResponsesStream(body) => {
                release_slot(slot);
                self.record_count(&model_name, CountKind::Success);
                Ok(AsyncAnswer::Response(Box::new(body)))
            }
        }
    }

    // litellm_params, the silent mirrors, the deployment's kwargs update and compaction, then the slot.
    async fn attempt_arguments(
        &self,
        context: &mut AttemptContext,
    ) -> Result<(RequestMap, Option<Box<dyn DeploymentSlot>>), RouterError> {
        let parts = self.parts.as_ref();
        let deployment = context.deployment.clone();
        let mut params = parts.reasoning.params(&deployment, &context.request);
        self.start_async_mirrors(&mut params, context)?;
        let model_name = text_field(&params, "model")?.to_owned();
        context.model_name = Some(model_name.clone());
        let mut arguments = finish_arguments(
            &mut params,
            parts.clients.as_ref(),
            context,
            ClientKind::Async,
            self.settings.cache_responses,
        )?;
        self.record_count(&model_name, CountKind::Total);
        arguments.shift_remove(SILENT_MODEL);
        arguments.shift_remove(INCLUDE_FALLBACK_ERRORS);
        let arguments = parts
            .compaction
            .compact(&deployment, arguments, CHAT_SURFACE)
            .await?;
        let slot = parts.clients.slot(&deployment, &context.request);
        Ok((arguments, slot))
    }

    fn start_async_mirrors(
        &self,
        params: &mut JsonObject,
        context: &AttemptContext,
    ) -> Result<(), RouterError> {
        for invocation in silent_mirrors(self, params, &context.messages, &context.request)? {
            let _mirror = self.parts.silent.start(invocation);
        }
        Ok(())
    }

    // _acompletion's two except arms: the timeout debug text, the fail counter and B017's stamps.
    fn attempt_error(
        &self,
        mut error: RouterError,
        deployment: Option<&Deployment>,
        model_name: Option<&str>,
        request: &RequestMap,
    ) -> RouterError {
        append_timeout_debug(
            &mut error,
            deployment,
            self.settings.expose_router_debug_in_errors,
        );
        if !matches!(error.class, ErrorClass::Timeout(_))
            && let Some(model_name) = model_name
        {
            self.record_count(model_name, CountKind::Fail);
        }
        if let Some(deployment) = deployment {
            self.parts.stamps.stamp(&mut error, deployment, request);
        }
        error
    }
}

// _acompletion's and _completion's preamble: the group, the messages and the streaming fallback's request copy.
pub(crate) fn attempt_request(
    request: &mut RequestMap,
) -> Result<(String, Json, RequestMap, Option<String>), RouterError> {
    let group = text_field(request, "model")?.to_owned();
    let messages = Json::List(message_list(request)?);
    let mut stream_request = request.clone();
    stream_request.insert(String::from("model"), Json::Text(group.clone()));
    let specific = optional_text_removed(request, "specific_deployment")?;
    Ok((group, messages, stream_request, specific))
}

// litellm.expose_router_debug_in_errors appends the deployment's two timeout params to a timeout.
fn append_timeout_debug(error: &mut RouterError, deployment: Option<&Deployment>, expose: bool) {
    let ErrorClass::Timeout(details) = &mut error.class else {
        return;
    };
    if !expose {
        return;
    }
    let params = deployment.map(|picked| &picked.litellm_params);
    let request_timeout = debug_value(params.and_then(|fields| fields.get("request_timeout")));
    let timeout = debug_value(params.and_then(|fields| fields.get("timeout")));
    let debug = format!("request_timeout: {request_timeout}\ntimeout: {timeout}");
    let message = &mut details.context.message;
    message.push_str("\n\nDeployment Info: ");
    message.push_str(&debug);
}
