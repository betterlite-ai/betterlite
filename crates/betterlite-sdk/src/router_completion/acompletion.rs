use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::answer_metadata::{ASYNC_CALL, Answered, stamped, timed_call};
use super::mirror::silent_mirrors;
use super::ports::CallCompaction;
use super::support::{
    AttemptContext, ClientKind, content_policy_error, debug_value, finish_arguments, message_list,
    optional_text_removed, provider_name, release_slot, text_field,
};
use super::types::{
    AsyncAnswer, AsyncAttempt, AttemptScope, Deployment, DeploymentSlot, PromptCalls, RetryFailure,
    RouterError, RouterService, Selection, StreamTakeover,
};
use super::{CountKind, INCLUDE_FALLBACK_ERRORS, RouterCompletion, SILENT_MODEL};
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::state::LoggingHandle;

// Every retry, fallback hop and stream fallback of one call runs through the same compaction handle.
pub(crate) struct RouterAsyncAttempt {
    pub(crate) router: RouterCompletion,
    pub(crate) compaction: Arc<dyn CallCompaction>,
    pub(crate) scope: AttemptScope,
}

#[async_trait]
impl AsyncAttempt for RouterAsyncAttempt {
    fn logging(&self) -> Option<&LoggingHandle> {
        self.scope.logging.as_ref()
    }

    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        Ok(self.call_for_retry(request).await?)
    }

    // Router._acompletion, whose failure hands the walk the pick the attempt's pre-routing hook stamped
    async fn call_for_retry(&self, request: RequestMap) -> Result<AsyncAnswer, RetryFailure> {
        let router = &self.router;
        let mut context = begin_attempt(router, &self.compaction, &self.scope, request).await?;
        let outcome = complete_attempt(router, &self.compaction, &mut context).await;
        outcome.map_err(|error| {
            let deployed = text_field(&context.deployment.litellm_params, "model").ok();
            let model_name = context.model_name.as_ref().and(deployed);
            let deployment = Some(&context.deployment);
            let failed = attempt_error(router, error, deployment, model_name, &context.request);
            RetryFailure {
                error: Box::new(failed),
                retry_skip_deployment_id: None,
                pre_routing_selection: router.parts.stamps.pre_routing_selection(&context.request),
            }
        })
    }
}

pub(crate) struct QueuedCompletion {
    pub(crate) router: RouterCompletion,
    pub(crate) scope: AttemptScope,
}

#[async_trait]
impl AsyncAttempt for QueuedCompletion {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        run_queued(&self.router, &self.scope, request).await
    }
}

// The queued call never reads a priority again, so a default_priority cannot send it round the queue.
async fn run_queued(
    router: &RouterCompletion,
    scope: &AttemptScope,
    request: RequestMap,
) -> Result<AsyncAnswer, RouterError> {
    let started = router.parts.clock.now();
    let answer = PromptCalls(router, scope).with_fallbacks(request).await?;
    router.parts.metrics.service_success(
        RouterService::ACompletion,
        started,
        router.parts.clock.now(),
    );
    Ok(answer)
}

// _acompletion's deployment pick over the group, with its service hook and the effort drop.
pub(crate) async fn begin_attempt(
    router: &RouterCompletion,
    compaction: &Arc<dyn CallCompaction>,
    scope: &AttemptScope,
    mut request: RequestMap,
) -> Result<AttemptContext, RetryFailure> {
    let parts = router.parts.as_ref();
    let (group, mut messages, stream_request, specific) = attempt_request(&mut request)?;
    let selection = Selection(
        &group,
        &messages,
        specific.as_deref(),
        &request,
        scope.caller.as_deref(),
        Some(compaction.as_ref()),
    );
    let started = parts.clock.now();
    let deployment = match parts.routing.select_for_retry(&selection).await {
        Ok(picked) => picked.apply(&mut request, &mut messages),
        Err(failure) => {
            let error = Box::new(attempt_error(router, *failure.error, None, None, &request));
            return Err(RetryFailure { error, ..failure });
        }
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
        scope: scope.clone(),
    })
}

pub(crate) async fn complete_attempt(
    router: &RouterCompletion,
    compaction: &Arc<dyn CallCompaction>,
    context: &mut AttemptContext,
) -> Result<AsyncAnswer, RouterError> {
    let parts = router.parts.as_ref();
    let (arguments, slot) = attempt_arguments(router, compaction, context).await?;
    if let Err(error) = parts
        .routing
        .check(&context.deployment, &context.request)
        .await
    {
        release_slot(slot);
        return Err(error);
    }
    let target = parts.async_target.as_ref();
    let answered = match timed_call(parts, target, ASYNC_CALL, arguments, &context.scope).await {
        Ok(answered) => answered,
        Err(error) => {
            release_slot(slot);
            return Err(RouterError::from(error));
        }
    };
    finish_outcome(router, context, compaction, slot, answered).await
}

fn async_attempt(
    router: &RouterCompletion,
    compaction: &Arc<dyn CallCompaction>,
    scope: &AttemptScope,
) -> Arc<RouterAsyncAttempt> {
    Arc::new(RouterAsyncAttempt {
        router: router.clone(),
        compaction: Arc::clone(compaction),
        scope: scope.clone(),
    })
}

// The three shapes a provider answer takes, each releasing or handing on the deployment slot.
pub(super) async fn finish_outcome(
    router: &RouterCompletion,
    context: &AttemptContext,
    compaction: &Arc<dyn CallCompaction>,
    slot: Option<Box<dyn DeploymentSlot>>,
    answered: Answered,
) -> Result<AsyncAnswer, RouterError> {
    let parts = router.parts.as_ref();
    let deployed = text_field(&context.deployment.litellm_params, "model")?;
    let model_name = context.model_name.clone().unwrap_or_default();
    let (outcome, hidden) = stamped(parts, context, answered).await;
    match outcome {
        CallOutcome::Response(response) => {
            release_slot(slot);
            if parts
                .routing
                .blocks(&context.group, &response, &context.request)
            {
                return Err(content_policy_error(&context.group));
            }
            router.record_count(deployed, CountKind::Success);
            Ok(AsyncAnswer::Response(Box::new(response)))
        }
        CallOutcome::ChatStream(stream) => {
            router.record_count(deployed, CountKind::Success);
            let provider = provider_name(&context.deployment.litellm_params, &model_name);
            let takeover = StreamTakeover {
                hidden,
                provider,
                messages: context.messages.clone(),
                run: router
                    .fallback_run(context.stream_request.clone(), context.scope.caller.clone()),
                stream,
                model: model_name,
                slot,
                attempt: async_attempt(router, compaction, &context.scope),
            };
            Ok(AsyncAnswer::Stream(parts.streams.wrap(Box::new(takeover))))
        }
        CallOutcome::ResponsesStream(body) => {
            release_slot(slot);
            router.record_count(deployed, CountKind::Success);
            Ok(AsyncAnswer::Response(Box::new(body)))
        }
    }
}

// litellm_params, the silent mirrors, the deployment's kwargs update and compaction, then the slot.
async fn attempt_arguments(
    router: &RouterCompletion,
    compaction: &Arc<dyn CallCompaction>,
    context: &mut AttemptContext,
) -> Result<(RequestMap, Option<Box<dyn DeploymentSlot>>), RouterError> {
    let parts = router.parts.as_ref();
    let deployment = context.deployment.clone();
    let mut params = parts.reasoning.params(&deployment, &context.request);
    start_async_mirrors(router, &mut params, context)?;
    let model_name = text_field(&deployment.litellm_params, "model")?;
    let mut arguments = finish_arguments(router, &mut params, context, ClientKind::Async)?;
    context.model_name = Some(text_field(&arguments, "model")?.to_owned());
    router.record_count(model_name, CountKind::Total);
    arguments.shift_remove(SILENT_MODEL);
    arguments.shift_remove(INCLUDE_FALLBACK_ERRORS);
    let compacted = compaction.compact(&deployment, arguments).await?;
    let slot = parts.clients.slot(&deployment, &context.request)?;
    Ok((compacted, slot))
}

fn start_async_mirrors(
    router: &RouterCompletion,
    params: &mut JsonObject,
    context: &AttemptContext,
) -> Result<(), RouterError> {
    for invocation in silent_mirrors(router, params, context)? {
        let _mirror = router.parts.silent.start(invocation);
    }
    Ok(())
}

// _acompletion's two except arms: the timeout debug text, the fail counter and B017's stamps.
pub(crate) fn attempt_error(
    router: &RouterCompletion,
    mut error: RouterError,
    deployment: Option<&Deployment>,
    model_name: Option<&str>,
    request: &RequestMap,
) -> RouterError {
    append_timeout_debug(
        &mut error,
        deployment,
        router.settings.expose_router_debug_in_errors,
    );
    if !matches!(error.class, ErrorClass::Timeout(_))
        && let Some(name) = model_name
    {
        router.record_count(name, CountKind::Fail);
    }
    if let Some(picked) = deployment {
        router.parts.stamps.stamp(&mut error, picked, request);
    }
    error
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
