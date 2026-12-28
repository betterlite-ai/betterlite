use std::sync::Arc;
use std::vec::IntoIter;

use async_trait::async_trait;
use betterlite_error::openai::{OpenaiExceptionInput, map_openai_sdk_status};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde::Deserialize;

use super::RouterCompletion;
use super::acompletion::attempt_request;
use super::answer_metadata::{SYNC_CALL, stamped, timed_call};
use super::mirror::silent_mirrors;
use super::stream_fallback::completion_stream_fallback;
use super::support::{
    AttemptContext, ClientKind, content_policy_error, finish_arguments, mock_reply, provider_name,
    stream_flag, text_field,
};
use super::types::{
    AttemptScope, RouterError, Selection, SyncAnswer, SyncAttempt, SyncChunkStream,
};
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::{CallOutcome, ChatStream};
use crate::call_wrapper::error::{CallError, field_error};
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;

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
    let model_name = text_field(&params, "model")?.to_owned();
    context.model_name = Some(model_name);
    let arguments = finish_arguments(router, &mut params, context, ClientKind::Sync)?;
    let routing = parts.routing.as_ref();
    if routing.model_names_contains(&context.group) || !routing.has_model_id(&context.group) {
        routing
            .check_sync(&context.deployment, &context.request)
            .await?;
    }
    let target = routed_target(parts.sync_target.as_ref(), &arguments);
    let answered = timed_call(
        parts,
        target,
        SYNC_CALL,
        arguments,
        context.scope.logging.as_ref(),
    )
    .await?;
    let (outcome, hidden) = stamped(parts, context, answered).await;
    match outcome {
        CallOutcome::Response(response)
            if routing.blocks(&context.group, &response, &context.request) =>
        {
            Err(content_policy_error(&context.group))
        }
        CallOutcome::Response(body) | CallOutcome::ResponsesStream(body) => {
            Ok(SyncAnswer::Response(Box::new(body)))
        }
        CallOutcome::ChatStream(stream) => Ok(wrap_sync_stream(router, context, stream, hidden)),
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PythonMock {
    Failure {
        status: u16,
        message: String,
    },
    Reply {
        body: Box<JsonObject>,
        chunks: Box<[JsonObject; 2]>,
    },
}

fn python_mock(arguments: &RequestMap) -> Option<&Json> {
    if let Some(Json::Object(fields)) = arguments.get("mock_response") {
        fields.get("_betterlite_router_mock")
    } else {
        None
    }
}

pub(super) fn routed_target<'call>(
    target: &'call dyn CallTarget,
    arguments: &RequestMap,
) -> &'call dyn CallTarget {
    if python_mock(arguments).is_some() {
        &PythonMockTarget
    } else {
        target
    }
}

struct PythonMockTarget;

#[async_trait]
impl CallTarget for PythonMockTarget {
    fn name(&self) -> &'static str {
        "completion"
    }

    async fn call(
        &self,
        arguments: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        let payload =
            python_mock(&arguments).ok_or_else(|| field_error("mock_response", "a router mock"))?;
        let mock = serde_json::to_value(payload)
            .and_then(serde_json::from_value)
            .map_err(|_error| field_error("mock_response", "a router mock"))?;
        let model =
            text_field(&arguments, "model").map_err(|error| CallError::from(error.class))?;
        match mock {
            PythonMock::Failure { status, message } => Err(CallError::from(map_openai_sdk_status(
                &OpenaiExceptionInput {
                    model: model.to_owned(),
                    custom_llm_provider: model
                        .split_once('/')
                        .map_or("openai", |(provider, _)| provider)
                        .to_owned(),
                    error_str: message,
                    status_code: Some(status),
                    status_code_is_synthesized: false,
                    message: None,
                    body: None,
                },
            ))),
            PythonMock::Reply { body, chunks } => {
                let stream =
                    stream_flag(&arguments).map_err(|error| CallError::from(error.class))?;
                Ok(mock_reply(model, stream, *body, *chunks))
            }
        }
    }

    async fn retry(
        &self,
        arguments: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.call(arguments, logging).await
    }
}

fn wrap_sync_stream(
    router: &RouterCompletion,
    context: &AttemptContext,
    stream: ChatStream,
    hidden: JsonObject,
) -> SyncAnswer {
    let model = context.model_name.clone().unwrap_or_default();
    let provider = provider_name(&context.deployment.litellm_params, &model);
    let source = buffered_source(stream, model, provider, hidden);
    let fallback = completion_stream_fallback(
        router,
        source,
        context.stream_request.clone(),
        context.messages.clone(),
        context.scope.clone(),
    );
    SyncAnswer::Stream(Box::new(fallback))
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
