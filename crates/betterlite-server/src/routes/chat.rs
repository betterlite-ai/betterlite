pub(crate) mod headers;
pub(crate) mod prompt_execution;
pub(crate) mod streaming;

use streaming::{ChatCalls, render_stream};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_context::call_context::{CallContext as DispatchContext, CallInputs};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::chat::first_message::first_message_has_content;
use betterlite_core::operation::chat::{ChatCall, ChatRequest as DispatchChatRequest, ChatResult};
use betterlite_core::operation::{CallResult, Operation};
use betterlite_error::envelope::EnvelopeError;
use betterlite_error::normalize::{ErrorFacts, Normalizer, class::Class, provider::provider_facts};
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::chat::{ChatRequest, RequestError};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use std::sync::Arc;
use std::time::{Instant, SystemTime};
use uuid::Uuid;

use crate::api::request_intake::{
    self, IntakeCaller, IntakeFailure, IntakeOutcome, apply_edge_overrides,
};
use crate::pre_call::rewrites::resolve_call_id;
use crate::route_read_through::route_with_read_through;
use crate::routing::simple_shuffle::pick_deployment;
use crate::server::failure;
use crate::server::render::{FailureShape, plain_failure};
use crate::state::ServerState;

use self::failure::{chat_failure, internal_failure, not_found_failure};
use headers::success_headers;

pub(crate) fn chat_routes_with_call_id(
    calls: Arc<ChatCalls>,
    include_call_id: bool,
) -> Result<Router, EnvelopeError> {
    let errors = Arc::new(ErrorLayer::new()?);
    let executor = Arc::clone(&calls.executor);
    let call_port: Arc<dyn ChatCall> = calls;
    let log = Arc::new(TracingCallLog);
    let dispatch = Arc::new(Dispatch::new(
        executor.deployments.clone(),
        Arc::new(NoRules),
        log,
    ));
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
        calls: call_port,
        dispatch,
        include_call_id,
        errors,
    }))
}

pub(crate) struct ErrorLayer {
    pub(crate) redactor: Redactor,
    pub(crate) normalizer: Normalizer,
}

impl ErrorLayer {
    pub(crate) fn new() -> Result<Self, EnvelopeError> {
        Ok(Self {
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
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
struct ChatRouteState {
    executor: Arc<ChatExecutor>,
    calls: Arc<dyn ChatCall>,
    dispatch: Arc<Dispatch>,
    include_call_id: bool,
    errors: Arc<ErrorLayer>,
}

#[derive(Clone)]
pub(crate) struct CallContext<'id> {
    pub(crate) id: &'id str,
    pub(crate) include_in_body: bool,
    pub(crate) started: Instant,
    pub(crate) errors: &'id ErrorLayer,
}

fn parse_chat_request(body: &Bytes, call: &mut CallContext<'_>) -> Result<ChatRequest, ChatError> {
    let request = match ChatRequest::parse(body) {
        Ok(request) => request,
        Err(source) => {
            if let RequestError::Body { source: json } = &source {
                // LiteLLM's _read_request_body treats an empty body as {} instead of raising.
                call.include_in_body &= body.is_empty() || !(json.is_syntax() || json.is_eof());
            }
            return Err(ChatError::from(source));
        }
    };
    Ok(request)
}

async fn chat_completion(
    State(state): State<ChatRouteState>,
    path_model: Option<Path<String>>,
    caller: IntakeCaller,
    request_headers: HeaderMap,
    body: Bytes,
) -> Response {
    let started = Instant::now();
    let header = request_headers.get("x-litellm-call-id");
    let call_id = resolve_call_id(header.and_then(|value| value.to_str().ok()));
    let mut call = CallContext {
        id: &call_id,
        include_in_body: state.include_call_id,
        started,
        errors: &state.errors,
    };
    let request = match parse_chat_request(&body, &mut call) {
        Ok(request) => request,
        Err(error) => {
            // only the dispatch's own terminal record covers a routed call; this covers one that never got there
            let message = call
                .errors
                .redactor
                .redact_internal_details(&error.to_string());
            tracing::warn!(error = %message, "chat request failed before dispatch");
            return failure(&error, &call, None);
        }
    };
    let (request, intake) = match intake_for(&caller, request, &body) {
        Ok(applied) => applied,
        Err(error) => return intake_failure(&error, &call),
    };
    let model = path_model
        .map(|Path(model)| model)
        .or_else(|| request.model.clone());
    let mut deployment =
        match routed_deployment(&state, model.as_deref(), caller.server.clone()).await {
            Ok(deployment) => deployment,
            Err(error) => return not_found_failure(&call, &error),
        };
    if let Some(outcome) = &intake {
        deployment = apply_edge_overrides(deployment, &outcome.result);
    }
    let has_content = first_message_has_content(&body);
    execute_chat(&state, &request, has_content, &deployment, &call).await
}

// intake runs only where the auth stage put a caller on the request; a route test without one stays bare
fn intake_for(
    caller: &IntakeCaller,
    request: ChatRequest,
    body: &[u8],
) -> Result<(ChatRequest, Option<IntakeOutcome>), IntakeFailure> {
    let (Some(server), Some(_auth)) = (caller.server.as_deref(), caller.auth.as_ref()) else {
        return Ok((request, None));
    };
    let outcome = request_intake::run(server, caller, &request, body)?;
    Ok((outcome.request, Some(outcome)))
}

fn intake_failure(failure: &IntakeFailure, call: &CallContext<'_>) -> Response {
    let message = if failure.status.is_server_error() {
        call.errors
            .redactor
            .redact_internal_details(&failure.message)
    } else {
        failure.message.clone()
    };
    tracing::warn!(error = %message, "chat request failed during intake");
    plain_failure(
        call,
        None,
        FailureShape {
            status: failure.status,
            error_type: failure.error_type,
            param: failure.param.clone(),
            message,
            repeat_message: false,
        },
    )
}

async fn routed_deployment(
    state: &ChatRouteState,
    model: Option<&str>,
    server: Option<Arc<ServerState>>,
) -> Result<ChatDeployment, ProxyModelNotFoundError> {
    let model_text = model.map(str::to_owned);
    let read_through =
        server.and_then(|server_state| server_state.model_read_through.read_through.clone());
    let executor = Arc::clone(&state.executor);
    // the AsyncFn bound cannot prove Send for a captured reference, so the attempt owns its reads
    let attempt = move || {
        let shared_executor = Arc::clone(&executor);
        let shared_model = model_text.clone();
        async move {
            let text = shared_model.as_deref().unwrap_or("None");
            let route = route_endpoint("acompletion").unwrap_or("acompletion");
            let deployment = pick_deployment(&shared_executor, text)
                .map_err(|_error| ProxyModelNotFoundError::new(route, text, true))?;
            Ok(deployment.clone())
        }
    };
    route_with_read_through(model, read_through.as_deref(), attempt).await
}

async fn execute_chat(
    state: &ChatRouteState,
    request: &ChatRequest,
    has_content: bool,
    deployment: &ChatDeployment,
    call: &CallContext<'_>,
) -> Response {
    let operation = Operation::Chat(DispatchChatRequest {
        call_id: call.id.to_owned(),
        model_id: deployment.model_id.clone(),
        request: Box::new(request.clone()),
        first_message_has_content: has_content,
        calls: Arc::clone(&state.calls),
    });
    let context = DispatchContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    });
    match state.dispatch.execute(operation, &context).await {
        Ok(CallResult::Chat(ChatResult::Completion(answer))) => {
            let response_headers = success_headers(
                &answer.upstream_headers,
                deployment,
                call.id,
                answer.upstream_time,
                call.started.elapsed(),
            );
            let json = [(CONTENT_TYPE, HeaderValue::from_static("application/json"))];
            (response_headers, json, answer.body).into_response()
        }
        Ok(CallResult::Chat(ChatResult::Stream(answer))) => {
            render_stream(answer, deployment, request, call)
        }
        Ok(_) => dispatch_failure(
            DispatchError::NotBuilt { entry: "chat" },
            call,
            Some(deployment),
        ),
        Err(error) => dispatch_failure(error, call, Some(deployment)),
    }
}

fn dispatch_failure(
    error: DispatchError,
    call: &CallContext<'_>,
    deployment: Option<&ChatDeployment>,
) -> Response {
    match error {
        DispatchError::Chat { source } => chat_failure(&source, call, deployment),
        DispatchError::Rules { source } => internal_failure(&source.to_string(), call, deployment),
        DispatchError::DeadlineExpired { .. } => failure(&ChatError::Timeout, call, deployment),
        DispatchError::MissingDeployment { model_id } => failure(
            &ChatError::UnknownModel { model: model_id },
            call,
            deployment,
        ),
        DispatchError::Rejected {
            status,
            error_type,
            param,
            message,
            ..
        } => plain_failure(
            call,
            deployment,
            FailureShape {
                status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                error_type: &error_type,
                param,
                message,
                repeat_message: false,
            },
        ),
        DispatchError::Embedding { .. }
        | DispatchError::NotBuilt { .. }
        | DispatchError::UnknownOperation { .. }
        | DispatchError::MismatchedOperation { .. } => {
            internal_failure("the chat call could not be dispatched", call, deployment)
        }
    }
}

mod failure;
mod tests;
