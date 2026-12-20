use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::mirror::silent_mirrors;
use super::support::{
    AttemptContext, ClientKind, content_policy_error, debug_value, finish_arguments,
    initial_hidden_params, message_list, optional_text_removed, provider_name, release_slot,
    text_field, with_identity,
};
use super::types::{
    AsyncAnswer, AsyncAttempt, Deployment, DeploymentSlot, RouterError, RouterService, Selection,
    StreamTakeover,
};
use super::{CHAT_SURFACE, CountKind, INCLUDE_FALLBACK_ERRORS, RouterCompletion, SILENT_MODEL};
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
        run_queued(&self.0, request).await
    }
}

// async_function_with_fallbacks' body here: B310 walking an attempt that runs one deployment.
pub(crate) async fn run_fallback_chain(
    router: &RouterCompletion,
    request: RequestMap,
) -> Result<AsyncAnswer, RouterError> {
    let attempt: Arc<dyn AsyncAttempt> = Arc::new(RouterAsyncAttempt(router.clone()));
    let run = router.fallback_run(request);
    router.parts.fallbacks.run(Box::new(run), attempt).await
}

// The queued call never reads a priority again, so a default_priority cannot send it round the queue.
async fn run_queued(
    router: &RouterCompletion,
    request: RequestMap,
) -> Result<AsyncAnswer, RouterError> {
    let started = router.parts.clock.now();
    let answer = run_fallback_chain(router, request).await?;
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
    mut request: RequestMap,
) -> Result<AttemptContext, RouterError> {
    let parts = router.parts.as_ref();
    let (group, messages, stream_request, specific) = attempt_request(&mut request)?;
    let selection = Selection(&group, &messages, specific.as_deref(), &request);
    let started = parts.clock.now();
    let deployment = match parts.routing.select(&selection).await {
        Ok(deployment) => deployment,
        Err(error) => return Err(attempt_error(router, error, None, None, &request)),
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

pub(crate) async fn complete_attempt(
    router: &RouterCompletion,
    context: &mut AttemptContext,
) -> Result<AsyncAnswer, RouterError> {
    let parts = router.parts.as_ref();
    let (arguments, slot) = attempt_arguments(router, context).await?;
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
    finish_outcome(router, context, slot, outcome)
}

// The three shapes a provider answer takes, each releasing or handing on the deployment slot.
fn finish_outcome(
    router: &RouterCompletion,
    context: &AttemptContext,
    slot: Option<Box<dyn DeploymentSlot>>,
    outcome: CallOutcome,
) -> Result<AsyncAnswer, RouterError> {
    let parts = router.parts.as_ref();
    let model_name = context.model_name.clone().unwrap_or_default();
    let hidden = initial_hidden_params(&context.deployment, parts.api_base.as_ref());
    match outcome {
        CallOutcome::Response(response) => {
            release_slot(slot);
            if parts
                .routing
                .blocks(&context.group, &response, &context.request)
            {
                return Err(content_policy_error(&context.group));
            }
            router.record_count(&model_name, CountKind::Success);
            Ok(AsyncAnswer::Response(with_identity(response, hidden)))
        }
        CallOutcome::ChatStream(stream) => {
            router.record_count(&model_name, CountKind::Success);
            let provider = provider_name(&context.deployment.litellm_params, &model_name);
            let takeover = StreamTakeover {
                hidden,
                provider,
                messages: context.messages.clone(),
                run: router.fallback_run(context.stream_request.clone()),
                stream,
                model: model_name,
                slot,
                attempt: Arc::new(RouterAsyncAttempt(router.clone())),
            };
            Ok(AsyncAnswer::Stream(parts.streams.wrap(Box::new(takeover))))
        }
        CallOutcome::ResponsesStream(body) => {
            release_slot(slot);
            router.record_count(&model_name, CountKind::Success);
            Ok(AsyncAnswer::Response(with_identity(body, hidden)))
        }
    }
}

// litellm_params, the silent mirrors, the deployment's kwargs update and compaction, then the slot.
async fn attempt_arguments(
    router: &RouterCompletion,
    context: &mut AttemptContext,
) -> Result<(RequestMap, Option<Box<dyn DeploymentSlot>>), RouterError> {
    let parts = router.parts.as_ref();
    let deployment = context.deployment.clone();
    let mut params = parts.reasoning.params(&deployment, &context.request);
    start_async_mirrors(router, &mut params, context)?;
    let model_name = text_field(&params, "model")?.to_owned();
    context.model_name = Some(model_name.clone());
    let mut arguments = finish_arguments(
        &mut params,
        parts.clients.as_ref(),
        context,
        ClientKind::Async,
        router.settings.cache_responses,
    )?;
    router.record_count(&model_name, CountKind::Total);
    arguments.shift_remove(SILENT_MODEL);
    arguments.shift_remove(INCLUDE_FALLBACK_ERRORS);
    let compacted = parts
        .compaction
        .compact(&deployment, arguments, CHAT_SURFACE)
        .await?;
    let slot = parts.clients.slot(&deployment, &context.request);
    Ok((compacted, slot))
}

fn start_async_mirrors(
    router: &RouterCompletion,
    params: &mut JsonObject,
    context: &AttemptContext,
) -> Result<(), RouterError> {
    for invocation in silent_mirrors(router, params, &context.messages, &context.request)? {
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
