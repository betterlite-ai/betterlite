pub(crate) mod blocked;
pub(crate) mod call_hooks;
pub(crate) mod headers;
pub(crate) mod prompt_execution;
pub(crate) mod provider_fields;
pub(crate) mod streaming;

use streaming::ChatCalls;
use streaming::render::render_stream;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::request::Parts;
use axum::response::Response;
use axum::routing::post;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::chat::{ChatCall, ChatRequest as DispatchChatRequest, ChatResult};
use betterlite_core::operation::{CallResult, Operation};
use betterlite_error::envelope::EnvelopeError;
use betterlite_error::normalize::{ErrorFacts, Normalizer, class::Class, provider::provider_facts};
use betterlite_models::identity::provider_id::ProviderId as Id;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::chat::{ChatRequest, RequestError, StreamOptions};
use betterlite_provider::provider::Provider;
use betterlite_redact::secret::Redactor;
use betterlite_tokenizer::count::Counter;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::OnceCell;

use crate::api::request_intake::IntakeCaller;
use crate::app::inference::chat_stream::StreamCaller;
use crate::app::inference::failure_logging::{FailureExit, FailureSlot};
use crate::app::inference::response_cache::CacheStepSlot;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::success_logging::SuccessExit;
use crate::pre_call::rewrites::resolve_call_id;
use crate::server::failure;
use crate::state::ServerState;

use self::answer::completion_response;
use self::cached::store_answer;
use self::call_hooks::{Hooked, StepSlot, dispatch_call, request_data};
use self::failed_call::call_failed;
use self::failure::{dispatch_failure, not_found_failure};
use self::intake::{bare_prepared, routed_deployment};
use self::stepped::{StepRequest, stepped_chat};

pub(crate) fn chat_routes_with_call_id(
    calls: Arc<ChatCalls>,
    include_call_id: bool,
) -> Result<Router, EnvelopeError> {
    let executor = Arc::clone(&calls.executor);
    let errors = Arc::new(ErrorLayer::new(Redactor::clone(&executor.redactor))?);
    let counter = Arc::clone(&calls.counter);
    let call_port: Arc<dyn ChatCall> = calls;
    let router = Router::new()
        .route("/chat/completions", post(chat_completion))
        .route("/v1/chat/completions", post(chat_completion))
        .route("/engines/{model}/chat/completions", post(chat_completion))
        .route(
            "/openai/deployments/{model}/chat/completions",
            post(chat_completion),
        );
    Ok(router.with_state(ChatRouteState {
        executor,
        counter,
        calls: call_port,
        include_call_id,
        errors,
        step: Arc::new(OnceCell::new()),
        cache: Arc::new(OnceCell::new()),
        failure: Arc::new(OnceCell::new()),
    }))
}

pub(crate) struct ErrorLayer {
    pub(crate) redactor: Redactor,
    pub(crate) normalizer: Normalizer,
}

impl ErrorLayer {
    pub(crate) fn new(redactor: Redactor) -> Result<Self, EnvelopeError> {
        Ok(Self {
            redactor,
            normalizer: Normalizer::new()?,
        })
    }

    pub(crate) fn log_normalized_error(&self, error: &ChatError, message: &str, status: u16) {
        let facts = if let ChatError::Provider { response } = error {
            provider_facts(response.status, &response.body, &self.redactor)
        } else {
            let class = match error {
                ChatError::Timeout => Class::Timeout,
                ChatError::Http { .. } => Class::APIConnectionError,
                ChatError::UnknownModel { .. }
                | ChatError::UnknownProvider { .. }
                | ChatError::Request { .. }
                | ChatError::Streaming
                | ChatError::UnsupportedProvider { .. }
                | ChatError::MissingApiKey
                | ChatError::Provider { .. }
                | ChatError::Encode { .. }
                | ChatError::Decode { .. }
                | ChatError::TooLarge => Class::Other,
            };
            ErrorFacts {
                proxy_type: None,
                message: message.to_owned(),
                class,
                status_code: Some(status),
                rate_limit_type: None,
            }
        };
        let normalized_error = self.normalizer.normalize(Some(&facts));
        tracing::warn!(normalized_error, "chat request failed");
    }
}

#[derive(Clone)]
pub(crate) struct ChatRouteState {
    executor: Arc<ChatExecutor>,
    // the ChatCalls token counter, so a parked stream's failure row can be priced
    counter: Arc<Counter>,
    calls: Arc<dyn ChatCall>,
    include_call_id: bool,
    errors: Arc<ErrorLayer>,
    step: StepSlot,
    cache: CacheStepSlot,
    failure: FailureSlot,
}

#[derive(Clone)]
pub(crate) struct CallContext<'id> {
    pub(crate) id: &'id str,
    pub(crate) include_in_body: bool,
    pub(crate) started: Instant,
    pub(crate) errors: &'id ErrorLayer,
}

fn parsed_request(body: &[u8], call: &mut CallContext<'_>) -> Result<ChatRequest, Box<Response>> {
    let source = match ChatRequest::parse(body) {
        Ok(request) => return Ok(request),
        Err(source) => source,
    };
    if let RequestError::Body { source: json } = &source {
        // LiteLLM's _read_request_body treats an empty body as {} instead of raising.
        call.include_in_body &= body.is_empty() || !(json.is_syntax() || json.is_eof());
    }
    let error = ChatError::from(source);
    // only the dispatch's own terminal record covers a routed call; this covers one that never got there
    let message = call
        .errors
        .redactor
        .redact_internal_details(&error.to_string());
    tracing::warn!(error = %message, "chat request failed before dispatch");
    Err(Box::new(failure(&error, call, None)))
}

async fn chat_completion(
    State(state): State<ChatRouteState>,
    model_in_path: Option<Path<String>>,
    caller: IntakeCaller,
    parts: Parts,
    body: Bytes,
) -> Response {
    let started = Instant::now();
    let path_model = model_in_path.map(|Path(model)| model);
    let step_inputs = (caller.server.clone(), request_data(&body));
    if let (Some(server), Some(data)) = step_inputs {
        let request = StepRequest {
            server,
            parts,
            path_model,
            data,
        };
        return Box::pin(stepped_chat(&state, request, &caller, started)).await;
    }
    let header = caller.headers.get("x-litellm-call-id");
    let call_id = resolve_call_id(header.and_then(|value| value.to_str().ok()));
    let mut call = CallContext {
        id: &call_id,
        include_in_body: state.include_call_id,
        started,
        errors: &state.errors,
    };
    let request = match parsed_request(&body, &mut call) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let prepared = bare_prepared(&caller, request, &body);
    let model = path_model.or_else(|| prepared.request.model.clone());
    let (deployment, slot) = match routed_deployment(&state, model.as_deref(), &caller).await {
        Ok(deployment) => deployment,
        Err(error) => return not_found_failure(&call, &error),
    };
    let routed = prepared.routed(slot);
    Box::pin(execute_chat(&state, routed, &deployment, &call)).await
}

// the request as intake left it, and what its stream hands the SSE data generator
pub(crate) struct PreparedChat {
    pub(crate) request: ChatRequest,
    pub(crate) has_content: bool,
    pub(crate) stream: Option<StreamCaller>,
    pub(crate) stepped: Option<Stepped>,
}

// what the pre-call step returned, kept for the hooks and the stream for the rest of the request
pub(crate) struct Stepped {
    pub(crate) hooked: Hooked,
    pub(crate) exit: SuccessExit,
    pub(crate) failure: Arc<FailureExit>,
    pub(crate) server: Arc<ServerState>,
    pub(crate) parts: Parts,
    pub(crate) client_model: Option<String>,
    // the response cache attempt a miss carries to the store once the answer is in
    pub(crate) cache: Option<Box<CacheAttempt>>,
}

async fn execute_chat(
    state: &ChatRouteState,
    mut prepared: PreparedChat,
    deployment: &ChatDeployment,
    call: &CallContext<'_>,
) -> Response {
    // Dispatch must resolve the request's routed deployment, including intake overrides.
    let log = Arc::new(TracingCallLog);
    let dispatch = Dispatch::new(vec![deployment.clone()], Arc::new(NoRules), log);
    let request = dispatch_request(&prepared.request, deployment);
    let operation = Operation::Chat(DispatchChatRequest {
        call_id: call.id.to_owned(),
        model_id: deployment.model_id.clone(),
        request: Box::new(request),
        first_message_has_content: prepared.has_content,
        calls: Arc::clone(&state.calls),
        logging: prepared
            .stepped
            .as_ref()
            .map(|step| Arc::clone(&step.hooked.logging)),
    });
    if let Some(step) = &prepared.stepped {
        let streaming = prepared.request.stream;
        let logging = &step.hooked.logging;
        step.exit.defer_for_guardrails(logging, streaming).await;
    }
    let hooked = prepared.stepped.as_mut().map(|step| &mut step.hooked);
    let result = dispatch_call(&dispatch, operation, call.id, hooked).await;
    match result {
        Ok(CallResult::Chat(ChatResult::Completion(answer))) => {
            store_answer(&prepared, &answer);
            Box::pin(completion_response(answer, deployment, call, prepared)).await
        }
        Ok(CallResult::Chat(ChatResult::Stream(answer))) => {
            let rendered = render_stream(answer, deployment, call, state, prepared);
            Box::pin(rendered).await
        }
        Ok(_) => dispatch_failure(
            DispatchError::NotBuilt { entry: "chat" },
            call,
            Some(deployment),
        ),
        Err(failure) => Box::pin(call_failed(failure, &prepared, call, deployment)).await,
    }
}

// These adapters shape provider chunks before the gateway applies the caller's stream options.
pub(crate) fn dispatch_request(request: &ChatRequest, deployment: &ChatDeployment) -> ChatRequest {
    let mut dispatched = request.clone();
    let id = Provider::slug(deployment).parse::<Id>();
    let wrapped = matches!(id, Ok(Id::Anthropic | Id::AnthropicText | Id::Chatgpt))
        || matches!(id, Ok(Id::Groq | Id::Cloudflare | Id::FireworksAi))
        || matches!(id, Ok(Id::Cohere | Id::CohereChat | Id::TogetherAi))
        || matches!(id, Ok(Id::Gigachat | Id::NlpCloud))
        || matches!(id, Ok(Id::Ollama | Id::OllamaChat))
        || matches!(id, Ok(Id::Triton | Id::Petals | Id::Oobabooga));
    if request.stream && wrapped {
        dispatched.stream_options = Some(StreamOptions {
            include_usage: Some(true),
        });
    }
    dispatched
}

mod answer;
mod cached;
mod failed_call;
mod failure;
mod intake;
mod stepped;
mod tests;
