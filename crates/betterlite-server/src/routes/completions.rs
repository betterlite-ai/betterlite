use crate::api::request_intake::IntakeCaller;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::request::Parts;
use axum::response::Response;
use axum::routing::post;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::deployment_request_params::collection_limits::{
    Layout, check_collections,
};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::text_completion::{
    ChatCallAnswer, ChatCallMode, TextCompletionCall, TextCompletionCallInput,
    TextCompletionFailure, TextCompletionRequest, TextCompletionResult,
};
use betterlite_core::operation::text_stream::TextStreamAnswer;
use betterlite_core::operation::{CallResult, Operation};
use betterlite_core::xai_mistral::fim;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::text_completion_execution::CompletionExecutor;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_provider::anthropic_dispatch::gateway::runtime::{AnthropicRuntime, RuntimeError};
use betterlite_tokenizer::count::Counter;
use tokio::sync::OnceCell;

use crate::app::inference::failure_logging::FailureSlot;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::response_cache::CacheStepSlot;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::pre_call::rewrites::resolve_call_id;
use crate::pre_call::step_port::PreCall;
use crate::routes::chat::call_hooks::failure::{exception, exception_response};
use crate::routes::chat::call_hooks::{CallFailure, RouteCall, dispatch_call, request_data};
use crate::state::ServerState;

use self::answer::completion_answer;
use self::blocked::hook_answer;
use self::bridge::{chat_bridge, text_answer, text_stream};
use self::cached::{store_completion, storing};
use self::error::{failure_answer, internal_failure, render, request_failure};
use self::failed::{call_failed, step_failure};
use self::stepped::{StepRequest, stepped_completion};
use self::success_log::{StreamExits, recorded, recorded_chat, stream_exits};

mod answer;
mod blocked;
mod bridge;
mod cached;
mod error;
mod failed;
mod options;
mod read_through;
mod stepped;
pub(crate) mod streaming;
mod success_log;
mod tests;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let mut router = Router::new();
    router = router.route("/completions", post(completions));
    router = router.route("/v1/completions", post(completions));
    router = router.route("/engines/{model}/completions", post(completions));
    router = router.route("/openai/deployments/{model}/completions", post(completions));
    router.with_state(completion_state(state))
}

fn completion_state(state: &Arc<ServerState>) -> CompletionState {
    let executor = Arc::clone(&state.executor);
    CompletionState {
        state: Arc::clone(state),
        execution: Arc::new(CompletionExecutor::new(
            executor.client.clone(),
            Arc::clone(&executor.model_cost),
        )),
        dispatch: Arc::new(Dispatch::new(
            executor.deployments.clone(),
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        )),
        include_call_id: state
            .config
            .sections
            .error_body_call_id
            .include_call_id_in_error_body,
        counter: None,
        anthropic: state.anthropic_runtime.runtime.clone(),
        step: pre_call_step(state),
        cache: Arc::new(OnceCell::new()),
        failure: Arc::new(OnceCell::new()),
    }
}

#[derive(Clone)]
struct CompletionState {
    state: Arc<ServerState>,
    execution: Arc<CompletionExecutor>,
    dispatch: Arc<Dispatch>,
    include_call_id: bool,
    // the token counter the application shares with the chat route, so an output-limit reply counts as it does
    counter: Option<Arc<Counter>>,
    // the one runtime the application built; a configuration it cannot load fails at startup, so the route builds none
    anthropic: Result<Arc<AnthropicRuntime>, Arc<RuntimeError>>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    cache: CacheStepSlot,
    // the failure exit compiles its redaction patterns, so the route builds it once, on its first stepped request
    failure: FailureSlot,
}

// one per request: LiteLLM's completion route answers a failure with the call id header alone, never with the provider's
struct CompletionCalls {
    state: Arc<ServerState>,
    execution: Arc<CompletionExecutor>,
    counter: Option<Arc<Counter>>,
    anthropic: Result<Arc<AnthropicRuntime>, Arc<RuntimeError>>,
    // a logged stream's chat chunks, which its end of stream assembles, and the steps a broken stream runs
    exits: Option<Arc<StreamExits>>,
}

impl CompletionCalls {
    // the runtime the application built; startup already refused a configuration whose runtime could not load
    fn anthropic(&self) -> Result<&Arc<AnthropicRuntime>, TextCompletionFailure> {
        self.anthropic
            .as_ref()
            .map_err(|error| TextCompletionFailure::internal(&error.as_ref().to_string()))
    }
}

#[async_trait]
impl TextCompletionCall for CompletionCalls {
    async fn complete(
        &self,
        call: TextCompletionCallInput<'_>,
    ) -> Result<TextCompletionResult, TextCompletionFailure> {
        text_answer(self, &call).await
    }

    async fn endpoint(&self, deployment: &ChatDeployment) -> CompletionEndpoint {
        self.execution.endpoint(deployment)
    }

    async fn stream(
        &self,
        call: TextCompletionCallInput<'_>,
    ) -> Result<TextStreamAnswer, TextCompletionFailure> {
        let answer = text_stream(self, &call).await?;
        Ok(recorded(answer, self.exits.as_ref()))
    }

    async fn chat(
        &self,
        mut call: TextCompletionCallInput<'_>,
        mode: ChatCallMode,
    ) -> Result<ChatCallAnswer, TextCompletionFailure> {
        // prefix_provider keeps the declared provider on the resolved model, so its prefix selects the FIM leaf
        let codestral = match &call.deployment.provider {
            Provider::Unsupported { model } => model.strip_prefix("text-completion-codestral/"),
            Provider::OpenAi { .. } => None,
        };
        let Some(model) = codestral else {
            // The chat merge must not reintroduce the two keywords the text bridge excludes.
            call.deployment.request_params.metadata = None;
            call.deployment.request_params.prompt_cache_retention = None;
            let bridged = chat_bridge(self, &call, mode).await?;
            return Ok(recorded_chat(bridged, self.exits.as_ref()));
        };
        let prompts = &self.anthropic()?.prompt_factory;
        let settings = &self.state.config.sections.codestral_credentials;
        let client = self.execution.client.clone();
        let answered = fim(&call, model, client, prompts, settings).await?;
        Ok(recorded_chat(answered, self.exits.as_ref()))
    }
}

async fn completions(
    State(mut state): State<CompletionState>,
    model_in_path: Option<Path<String>>,
    caller: IntakeCaller,
    parts: Parts,
    body: Bytes,
) -> Response {
    state.counter = parts.extensions.get::<Arc<Counter>>().cloned();
    let started = Instant::now();
    let path_model = model_in_path.map(|Path(model)| model);
    let header = caller.headers.get("x-litellm-call-id");
    let call_id = resolve_call_id(header.and_then(|value| value.to_str().ok()));
    // both routes count the text collections in the raw body, before a hook or a typed request copies them
    if let Err(error) = check_collections(&body, Layout::Body) {
        let raised = exception(error.to_string(), 400);
        return exception_response(&raised, Some(&call_id), state.include_call_id);
    }
    // the step runs where the server put itself on the request; a route test without it stays bare
    let stepped = caller
        .server
        .as_ref()
        .and_then(|_server| request_data(&body));
    if let Some(data) = stepped {
        let request = StepRequest {
            parts: &parts,
            path_model,
            data,
            started,
        };
        return Box::pin(stepped_completion(&state, request, &caller)).await;
    }
    let request = match CompletionRequest::parse(&body) {
        Ok(request) => request,
        Err(error) => return request_failure(&error, &body, &call_id, state.include_call_id),
    };
    let model = path_model.or_else(|| request.model.clone());
    let deployment = match read_through::route(&state.state, model.as_deref(), &caller).await {
        Ok(deployment) => deployment,
        Err(answer) => return render(&answer, Some(&call_id), state.include_call_id),
    };
    let call = RouteCall {
        id: &call_id,
        started,
        include_call_id: state.include_call_id,
        stepped: None,
        exit: None,
    };
    Box::pin(execute(&state, request, &deployment, call, None)).await
}

async fn execute(
    state: &CompletionState,
    request: CompletionRequest,
    deployment: &ChatDeployment,
    mut call: RouteCall<'_>,
    attempt: Option<Box<CacheAttempt>>,
) -> Response {
    let include = call.include_call_id;
    let asked_model = request.model.clone();
    let streaming = request.stream == Some(true);
    let failure = match step_failure(state, &call).await {
        Ok(failure) => failure,
        Err(error) => return internal_failure(&error.to_string(), call.id, include),
    };
    // only a logged stream keeps the chat chunks its end of stream assembles
    let exits = stream_exits(&call, failure.as_ref(), streaming).map(Arc::new);
    let endpoint = state.execution.endpoint(deployment);
    let operation = dispatch_operation(state, request, deployment, &call, exits.clone());
    let outcome = dispatch_call(&state.dispatch, operation, call.id, call.stepped.as_mut()).await;
    let mut result = match outcome {
        Ok(CallResult::TextCompletion(completion)) => completion,
        Ok(CallResult::TextStream(stream)) => {
            return streaming::render(storing(stream, attempt), deployment, &call, exits).await;
        }
        Ok(_) => {
            let unbuilt = DispatchError::NotBuilt {
                entry: "text_stream",
            };
            return render(&failure_answer(unbuilt), Some(call.id), include);
        }
        Err(CallFailure::Call(error)) => {
            return Box::pin(call_failed(error, &call, failure.as_deref())).await;
        }
        Err(CallFailure::Hook(error)) => {
            return Box::pin(hook_answer(error, streaming, deployment, call)).await;
        }
    };
    store_completion(attempt.as_deref(), &result);
    // common_request_processing._override_openai_response_model answers the model the client named
    if let Some(model) = asked_model {
        result.response.model = Some(model);
    }
    Box::pin(completion_answer(result, endpoint, deployment, call)).await
}

// the operation a completion request dispatches to, with the provider calls behind it and the step's state an xAI failure posts on
fn dispatch_operation(
    state: &CompletionState,
    mut request: CompletionRequest,
    deployment: &ChatDeployment,
    call: &RouteCall<'_>,
    exits: Option<Arc<StreamExits>>,
) -> Operation {
    deployment
        .request_params
        .text
        .fill(&mut request.passthrough);
    let calls = Arc::new(CompletionCalls {
        state: Arc::clone(&state.state),
        execution: Arc::clone(&state.execution),
        counter: state.counter.clone(),
        anthropic: state.anthropic.clone(),
        exits,
    });
    let streaming = request.stream == Some(true);
    let operation = TextCompletionRequest {
        call_id: call.id.to_owned(),
        model_id: deployment.model_id.clone(),
        request: Box::new(request),
        dispatch: Arc::clone(&state.dispatch),
        calls,
        logging: call.stepped.as_ref().map(|step| Arc::clone(&step.logging)),
    };
    if streaming {
        Operation::TextStream(operation)
    } else {
        Operation::TextCompletion(operation)
    }
}
