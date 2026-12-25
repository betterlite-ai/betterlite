use std::sync::Arc;
use std::vec::IntoIter;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::RouterCompletion;
use super::acompletion::attempt_request;
use super::mirror::silent_mirrors;
use super::stream_fallback::completion_stream_fallback;
use super::support::{
    AttemptContext, ClientKind, content_policy_error, finish_arguments, initial_hidden_params,
    provider_name, text_field, with_identity,
};
use super::types::{
    AttemptScope, RouterError, Selection, SyncAnswer, SyncAttempt, SyncChunkStream,
};
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::{CallOutcome, ChatStream};

// Router._completion as B310's blocking retry loop calls it.
pub(crate) struct RouterSyncAttempt {
    pub(crate) router: RouterCompletion,
    pub(crate) scope: AttemptScope,
}

#[async_trait]
impl SyncAttempt for RouterSyncAttempt {
    async fn call(&self, request: RequestMap) -> Result<SyncAnswer, RouterError> {
        completion_attempt(&self.router, &self.scope, request).await
    }
}

pub(crate) async fn run_sync_fallbacks(
    router: &RouterCompletion,
    scope: AttemptScope,
    request: RequestMap,
) -> Result<SyncAnswer, RouterError> {
    let attempt: Arc<dyn SyncAttempt> = Arc::new(RouterSyncAttempt {
        router: router.clone(),
        scope,
    });
    let run = router.fallback_run(request);
    router
        .parts
        .fallbacks
        .run_sync(Box::new(run), attempt)
        .await
}

// Router._completion: one blocking attempt, from the sync deployment pick to the stream wrapper.
async fn completion_attempt(
    router: &RouterCompletion,
    scope: &AttemptScope,
    mut request: RequestMap,
) -> Result<SyncAnswer, RouterError> {
    let parts = router.parts.as_ref();
    let (group, messages, stream_request, specific) = attempt_request(&mut request)?;
    let caller = scope.caller.as_deref();
    let selection = Selection(
        &group,
        &messages,
        specific.as_deref(),
        &request,
        caller,
        None,
    );
    let deployment = parts.routing.select_sync(&selection).await?;
    parts
        .reasoning
        .drop_effort(&deployment, &group, &mut request);
    let mut context = AttemptContext {
        group,
        messages,
        stream_request,
        deployment,
        request,
        model_name: None,
        scope: scope.clone(),
    };
    match run_sync_attempt(router, &mut context).await {
        Ok(answer) => Ok(answer),
        Err(mut error) => {
            parts
                .stamps
                .stamp(&mut error, &context.deployment, &context.request);
            Err(error)
        }
    }
}

// _completion's steps after the pick; it touches no counter, no service hook and no compaction.
async fn run_sync_attempt(
    router: &RouterCompletion,
    context: &mut AttemptContext,
) -> Result<SyncAnswer, RouterError> {
    let parts = router.parts.as_ref();
    let arguments = sync_arguments(router, context).await?;
    let outcome = parts
        .sync_target
        .call(arguments, context.scope.logging.as_ref())
        .await
        .map_err(RouterError::from)?;
    let model_name = context.model_name.clone().unwrap_or_default();
    let hidden = initial_hidden_params(&context.deployment, parts.api_base.as_ref());
    match outcome {
        CallOutcome::Response(response) => {
            if parts
                .routing
                .blocks(&context.group, &response, &context.request)
            {
                return Err(content_policy_error(&context.group));
            }
            Ok(SyncAnswer::Response(Box::new(with_identity(
                response, hidden,
            ))))
        }
        CallOutcome::ChatStream(stream) => {
            let provider = provider_name(&context.deployment.litellm_params, &model_name);
            let source = buffered_source(stream, model_name, provider, hidden);
            let fallback = completion_stream_fallback(
                router,
                source,
                context.stream_request.clone(),
                context.messages.clone(),
                context.scope.clone(),
            );
            Ok(SyncAnswer::Stream(Box::new(fallback)))
        }
        CallOutcome::ResponsesStream(body) => {
            Ok(SyncAnswer::Response(Box::new(with_identity(body, hidden))))
        }
    }
}

// litellm_params, the mirrors, the kwargs update, the gated pre-call checks and the final arguments.
async fn sync_arguments(
    router: &RouterCompletion,
    context: &mut AttemptContext,
) -> Result<RequestMap, RouterError> {
    let parts = router.parts.as_ref();
    let mut params = parts
        .reasoning
        .params(&context.deployment, &context.request);
    start_sync_mirrors(router, &mut params, context)?;
    let model_name = text_field(&params, "model")?.to_owned();
    context.model_name = Some(model_name);
    let cache = router.settings.cache_responses;
    let arguments = finish_arguments(
        &mut params,
        parts.clients.as_ref(),
        context,
        ClientKind::Sync,
        cache,
    )?;
    let routing = parts.routing.as_ref();
    if routing.model_names_contains(&context.group) || !routing.has_model_id(&context.group) {
        routing
            .check_sync(&context.deployment, &context.request)
            .await?;
    }
    Ok(arguments)
}

fn start_sync_mirrors(
    router: &RouterCompletion,
    params: &mut JsonObject,
    context: &AttemptContext,
) -> Result<(), RouterError> {
    for invocation in silent_mirrors(router, params, context)? {
        let _mirror = router.parts.silent.start_blocking(invocation);
    }
    Ok(())
}

// _completion's buffered CustomStreamWrapper: the chunks the sync target read, with the wrapper's identity.
struct BufferedSource {
    items: IntoIter<Json>,
    model: String,
    provider: Option<String>,
    hidden_params: JsonObject,
}

pub(super) fn buffered_source(
    stream: ChatStream,
    model: String,
    provider: Option<String>,
    hidden_params: JsonObject,
) -> Box<dyn SyncChunkStream> {
    let items = match stream.model_response {
        Json::List(chunks) => chunks,
        single @ (Json::Null
        | Json::Bool(_)
        | Json::Number(_)
        | Json::Text(_)
        | Json::Object(_)) => vec![single],
    };
    Box::new(BufferedSource {
        items: items.into_iter(),
        model,
        provider,
        hidden_params,
    })
}

impl SyncChunkStream for BufferedSource {
    fn next_chunk(&mut self) -> Option<Result<Json, RouterError>> {
        self.items.next().map(Ok)
    }

    fn close(&mut self) {
        self.items = Vec::new().into_iter();
    }

    fn hidden_params(&self) -> JsonObject {
        self.hidden_params.clone()
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }
}
