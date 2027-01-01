use std::sync::Arc;
use std::vec::IntoIter;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::RouterCompletion;
use super::acompletion::attempt_request;
use super::answer_metadata::{SYNC_CALL, stamped, timed_call};
use super::mirror::silent_mirrors;
use super::stream_fallback::completion_stream_fallback;
use super::support::{
    AttemptContext, ClientKind, content_policy_error, finish_arguments, provider_name, text_field,
};
use super::types::{
    AttemptScope, RouterError, Selection, SyncAnswer, SyncAttempt, SyncChunkStream,
};
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::{CallOutcome, ChatStream};
use crate::call_wrapper::state::LoggingHandle;

// Router._completion as B310's blocking retry loop calls it.
pub(crate) struct RouterSyncAttempt {
    pub(crate) router: RouterCompletion,
    pub(crate) scope: AttemptScope,
}

#[async_trait]
impl SyncAttempt for RouterSyncAttempt {
    fn logging(&self) -> Option<&LoggingHandle> {
        self.scope.logging.as_ref()
    }

    async fn call(&self, request: RequestMap) -> Result<SyncAnswer, RouterError> {
        completion_attempt(&self.router, &self.scope, request).await
    }
}

pub(crate) async fn run_sync_fallbacks(
    router: &RouterCompletion,
    scope: AttemptScope,
    request: RequestMap,
) -> Result<SyncAnswer, RouterError> {
    let run = router.fallback_run(request, scope.caller.clone());
    let attempt: Arc<dyn SyncAttempt> = Arc::new(RouterSyncAttempt {
        router: router.clone(),
        scope,
    });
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
    let mut params = parts
        .reasoning
        .params(&context.deployment, &context.request);
    for invocation in silent_mirrors(router, &mut params, context)? {
        let _mirror = parts.silent.start_blocking(invocation);
    }
    let arguments = finish_arguments(router, &mut params, context, ClientKind::Sync)?;
    context.model_name = Some(text_field(&arguments, "model")?.to_owned());
    let routing = parts.routing.as_ref();
    if routing.model_names_contains(&context.group) || !routing.has_model_id(&context.group) {
        routing
            .check_sync(&context.deployment, &context.request)
            .await?;
    }
    let answered = timed_call(
        parts,
        parts.sync_target.as_ref(),
        SYNC_CALL,
        arguments,
        &context.scope,
    )
    .await?;
    let (outcome, hidden) = stamped(parts, context, answered).await;
    sync_outcome(router, context, outcome, hidden)
}

fn sync_outcome(
    router: &RouterCompletion,
    context: &AttemptContext,
    outcome: CallOutcome,
    hidden: JsonObject,
) -> Result<SyncAnswer, RouterError> {
    let body = match outcome {
        CallOutcome::Response(response) => {
            if router
                .parts
                .routing
                .blocks(&context.group, &response, &context.request)
            {
                return Err(content_policy_error(&context.group));
            }
            response
        }
        CallOutcome::ChatStream(stream) => {
            let model_name = context.model_name.clone().unwrap_or_default();
            let provider = provider_name(&context.deployment.litellm_params, &model_name);
            let source = buffered_source(stream, model_name, provider, hidden);
            let fallback = completion_stream_fallback(
                router,
                source,
                context.stream_request.clone(),
                context.messages.clone(),
                context.scope.clone(),
            );
            return Ok(SyncAnswer::Stream(Box::new(fallback)));
        }
        CallOutcome::ResponsesStream(body) => body,
    };
    Ok(SyncAnswer::Response(Box::new(body)))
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
