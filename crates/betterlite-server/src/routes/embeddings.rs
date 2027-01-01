use crate::api::request_intake::IntakeCaller;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::embedding::{
    EmbeddingCall, EmbeddingFailure, EmbeddingRequest as DispatchEmbeddingRequest, EmbeddingResult,
    EmbeddingRoute, route_error,
};
use betterlite_core::operation::{CallResult, Operation};
use betterlite_http::error::HttpError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest};
use betterlite_provider::provider::embedding::Workers;
use betterlite_redact::secret::Redactor;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::OnceCell;

use crate::app::inference::failure_logging::FailureSlot;
use crate::app::inference::response_cache::CacheStepSlot;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::router_calls::text_executors::EMBEDDING;
use crate::app::inference::router_routing::single::unrouted;
use crate::pre_call::rewrites::resolve_call_id;
use crate::route_read_through::ModelReadThrough;
use crate::routes::chat::call_hooks::failure::{RaisedAt, exception_response, hook_exception};
use crate::routes::chat::call_hooks::{
    CallFailure, Hooked, RouteCall, StepSlot, dispatch_call, request_data,
};
use crate::routing::router_weights::strip_untrusted_root_controls;
use crate::server::chat_setup::provider_call::{CallError, Runtimes};
use crate::server::{ErrorBody, ErrorObject, RouterErrorFields};

use super::chat::headers::failure_headers;

use self::cached::{Logged, Lookup, Served, finished, looked_up};
use self::failed::call_failed;
use self::stepped::{StepRequest, answered, stepped_embedding};
use self::vertex::embedding_mocks_resolve;

mod cached;
mod failed;
mod provider;
mod provider_route;
pub(crate) mod routed;
mod stepped;
pub(crate) mod tests;
pub(crate) mod vertex;
mod wildcard;

pub(crate) fn embedding_routes(
    executor: Arc<ChatExecutor>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
    read_through: Option<Arc<dyn ModelReadThrough>>,
    runtimes: Runtimes<'_>,
) -> Router {
    let mut router = Router::new();
    router = router.route("/embeddings", post(embeddings));
    router = router.route("/v1/embeddings", post(embeddings));
    router = router.route("/engines/{model}/embeddings", post(embeddings));
    router = router.route("/openai/deployments/{model}/embeddings", post(embeddings));
    router.with_state(setup(executor, Ports(vertex, read_through), runtimes))
}

struct Ports(
    Option<Arc<dyn EmbeddingCall>>,
    Option<Arc<dyn ModelReadThrough>>,
);

fn setup(executor: Arc<ChatExecutor>, ports: Ports, runtimes: Runtimes<'_>) -> EmbeddingState {
    let Ports(vertex, read_through) = ports;
    let calls = vertex::calls(Arc::clone(&executor), vertex.clone(), runtimes);
    let log = Arc::new(TracingCallLog);
    let rows = executor.deployments.clone();
    let dispatch = Arc::new(Dispatch::new(rows, Arc::new(NoRules), log));
    EmbeddingState {
        executor,
        calls,
        vertex,
        dispatch,
        workers: Arc::default(),
        policies: Arc::default(),
        read_through,
        step: Arc::new(OnceCell::new()),
        cache: Arc::new(OnceCell::new()),
        failure: Arc::new(OnceCell::new()),
    }
}

#[derive(Clone)]
struct EmbeddingState {
    executor: Arc<ChatExecutor>,
    calls: Arc<dyn EmbeddingCall>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
    dispatch: Arc<Dispatch>,
    workers: Arc<Workers>,
    policies: Arc<vertex::Policies>,
    read_through: Option<Arc<dyn ModelReadThrough>>,
    step: StepSlot,
    cache: CacheStepSlot,
    // the failure exit compiles its redaction patterns, so the route builds it once, on its first stepped request
    failure: FailureSlot,
}

pub(crate) fn parse_request(body: &[u8]) -> Result<EmbeddingRequest, EmbeddingError> {
    let mut request = EmbeddingRequest::parse(body)?;
    strip_untrusted_root_controls(&mut request.passthrough);
    Ok(request)
}

async fn embeddings(
    State(state): State<EmbeddingState>,
    model_in_path: Option<Path<String>>,
    caller: IntakeCaller,
    parts: Parts,
    body: Bytes,
) -> Response {
    let (started, path_model) = (Instant::now(), model_in_path.map(|Path(model)| model));
    if let Some(server) = &caller.server {
        let fields = request_data(&body);
        if let Some(data) = fields {
            let request = StepRequest {
                server: Arc::clone(server),
                parts: &parts,
                path_model,
                data,
                started,
            };
            return Box::pin(stepped_embedding(&state, request, &caller)).await;
        }
    }
    let header = caller.headers.get("x-litellm-call-id");
    let call_id = resolve_call_id(header.and_then(|value| value.to_str().ok()));
    let redactor = &state.executor.redactor;
    let request = match parse_request(&body) {
        Ok(request) => request,
        Err(error) => return render(route_error(&error, redactor), &call_id, None, None),
    };
    let model = path_model.as_deref().or(request.model.as_deref());
    let read = state.read_through.as_deref();
    let deployment = match unrouted(&state.executor.deployments, model, read, EMBEDDING).await {
        Ok(row) => row,
        Err(missing) => return routed::not_found(&state, missing, &call_id),
    };
    let call = RouteCall {
        id: &call_id,
        started,
        include_call_id: false,
        stepped: None,
        exit: None,
    };
    execute(&state, request, deployment, call).await
}

async fn serve(
    state: &EmbeddingState,
    mut request: EmbeddingRequest,
    deployment: &ChatDeployment,
    id: &str,
    attempt: Option<Box<CacheAttempt>>,
) -> Result<Served, CallFailure<DispatchError>> {
    let pending = match Box::pin(looked_up(attempt, &mut request)).await {
        Lookup::Answered(answer) => {
            let logged = Logged::CacheHit;
            return Ok(Served { answer, logged });
        }
        Lookup::Call(kept) => kept,
    };
    let dispatch_request = DispatchEmbeddingRequest {
        call_id: id.to_owned(),
        model_id: deployment.model_id.clone(),
        request: Box::new(request),
        calls: Arc::clone(&state.calls),
    };
    let result = dispatch_embedding(&state.dispatch, dispatch_request, None).await?;
    Ok(finished(pending, result))
}

async fn execute(
    state: &EmbeddingState,
    request: EmbeddingRequest,
    deployment: &ChatDeployment,
    call: RouteCall<'_>,
) -> Response {
    let requested = request.model.clone();
    let redactor = &state.executor.redactor;
    match serve(state, request, deployment, call.id, None).await {
        Ok(served) => Box::pin(answered(served, requested, deployment, call, redactor)).await,
        Err(CallFailure::Call(error)) => {
            Box::pin(call_failed(error, deployment, call, None, redactor)).await
        }
        Err(CallFailure::Hook(error)) => {
            let raised = hook_exception(error, RaisedAt::Handler);
            exception_response(&raised, Some(call.id), call.include_call_id)
        }
    }
}

pub(crate) async fn dispatch_embedding(
    dispatch: &Dispatch,
    request: DispatchEmbeddingRequest,
    hooked: Option<&mut Hooked>,
) -> Result<EmbeddingResult, CallFailure<DispatchError>> {
    let call_id = request.call_id.clone();
    let operation = Operation::Embedding(request);
    let CallResult::Embedding(result) =
        dispatch_call(dispatch, operation, &call_id, hooked).await?
    else {
        return Err(CallFailure::Call(DispatchError::NotBuilt {
            entry: "embedding",
        }));
    };
    Ok(result)
}

// the route failure a dispatch error answers as
pub(crate) fn failed_route(error: DispatchError, redactor: &Redactor) -> EmbeddingRoute {
    match error {
        DispatchError::Embedding { source } => source.route(redactor),
        DispatchError::MissingDeployment { model_id } => {
            route_error(&EmbeddingError::UnknownModel { model: model_id }, redactor)
        }
        DispatchError::DeadlineExpired { .. } => route_error(
            &EmbeddingError::Http {
                source: HttpError::Timeout,
            },
            redactor,
        ),
        DispatchError::Rules { source } => {
            EmbeddingRoute::internal(redactor.redact_internal_details(&source.to_string()))
        }
        DispatchError::Chat { source } => {
            EmbeddingRoute::internal(redactor.redact_internal_details(&source.to_string()))
        }
        DispatchError::Rejected { message, .. } => {
            EmbeddingRoute::internal(redactor.redact_internal_details(&message))
        }
        DispatchError::Native { source, .. } => {
            EmbeddingRoute::internal(redactor.redact_internal_details(&source.to_string()))
        }
        DispatchError::NotBuilt { .. }
        | DispatchError::UnknownOperation { .. }
        | DispatchError::MismatchedOperation { .. } => EmbeddingRoute::internal(
            redactor.redact_internal_details("the embedding call could not be dispatched"),
        ),
    }
}

fn render(
    route: EmbeddingRoute,
    call_id: &str,
    deployment: Option<&ChatDeployment>,
    provider_specific_fields: Option<String>,
) -> Response {
    let status_code =
        StatusCode::from_u16(route.failure.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ErrorBody {
        error: ErrorObject {
            message: route.message,
            error_type: Some(route.failure.error_type),
            param: route.failure.param,
            code: route.failure.status.to_string(),
            provider_specific_fields: provider_specific_fields
                .map(|error| RouterErrorFields { error }),
            litellm_call_id: None,
        },
    };
    (
        status_code,
        failure_headers(None, route.upstream_headers.as_ref(), call_id, deployment),
        Json(body),
    )
        .into_response()
}

fn internal_message(
    message: &str,
    call_id: &str,
    deployment: Option<&ChatDeployment>,
    redactor: &Redactor,
) -> Response {
    render(
        EmbeddingRoute::internal(redactor.redact_internal_details(message)),
        call_id,
        deployment,
        None,
    )
}

fn embedding_port_failure(error: CallError<EmbeddingError>) -> EmbeddingFailure {
    match error {
        CallError::Route(route) => EmbeddingFailure::Route(route),
        CallError::Operation { source } => EmbeddingFailure::Internal {
            message: source.to_string(),
        },
        CallError::Mismatched => EmbeddingFailure::Mismatched,
    }
}
