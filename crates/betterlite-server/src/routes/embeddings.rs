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
use betterlite_core::operation::CallResult;
use betterlite_core::operation::Operation;
use betterlite_core::operation::embedding::EmbeddingFailure;
use betterlite_core::operation::embedding::{
    EmbeddingCall, EmbeddingRequest as DispatchEmbeddingRequest, EmbeddingResult, EmbeddingRoute,
    route_error,
};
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
use crate::pre_call::rewrites::resolve_call_id;
use crate::route_read_through::ModelReadThrough;
use crate::routes::chat::call_hooks::failure::{RaisedAt, exception_response, hook_exception};
use crate::routes::chat::call_hooks::{
    CallFailure, Hooked, RouteCall, StepSlot, dispatch_call, request_data,
};
use crate::routing::router_weights::strip_untrusted_root_controls;
use crate::server::chat_setup::provider_call::CallError;
use crate::server::chat_setup::provider_call::Runtimes;
use crate::server::{ErrorBody, ErrorObject, RouterErrorFields};

use super::chat::headers::failure_headers;

use self::cached::{Logged, Lookup, Served, finished, looked_up};
use self::failed::{StepFailure, call_failed};
use self::stepped::{StepRequest, answered, stepped_embedding};
use self::vertex::embedding_mocks_resolve;

mod cached;
mod failed;
mod provider_route;
mod read_through;
mod stepped;
mod tests;
pub(crate) mod vertex;

pub(crate) fn embedding_routes(
    executor: Arc<ChatExecutor>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
    read_through: Option<Arc<dyn ModelReadThrough>>,
    runtimes: Runtimes<'_>,
) -> Router {
    let calls = vertex::calls(Arc::clone(&executor), vertex.clone(), runtimes);
    let policies = vertex::policies(&executor);
    let log = Arc::new(TracingCallLog);
    let dispatch = Arc::new(Dispatch::new(
        executor.deployments.clone(),
        Arc::new(NoRules),
        log,
    ));
    let mut router = Router::new();
    router = router.route("/embeddings", post(embeddings));
    router = router.route("/v1/embeddings", post(embeddings));
    router = router.route("/engines/{model}/embeddings", post(embeddings));
    router = router.route("/openai/deployments/{model}/embeddings", post(embeddings));
    router.with_state(EmbeddingState {
        executor,
        calls,
        dispatch,
        vertex,
        workers: Arc::default(),
        policies: Arc::new(policies),
        read_through,
        step: Arc::new(OnceCell::new()),
        cache: Arc::new(OnceCell::new()),
        failure: Arc::new(OnceCell::new()),
    })
}

#[derive(Clone)]
struct EmbeddingState {
    executor: Arc<ChatExecutor>,
    calls: Arc<dyn EmbeddingCall>,
    dispatch: Arc<Dispatch>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
    workers: Arc<Workers>,
    policies: Arc<vertex::Policies>,
    read_through: Option<Arc<dyn ModelReadThrough>>,
    step: StepSlot,
    cache: CacheStepSlot,
    // the failure exit compiles its redaction patterns, so the route builds it once, on its first stepped request
    failure: FailureSlot,
}

// what a stepped request adds to its call: the cache lookup its data asked for and the route's failure exit
struct StepParts {
    attempt: Option<Box<CacheAttempt>>,
    failure: Option<StepFailure>,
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
    let started = Instant::now();
    let path_model = model_in_path.map(|Path(model)| model);
    let step_inputs = (caller.server.clone(), request_data(&body));
    if let (Some(server), Some(data)) = step_inputs {
        let request = StepRequest {
            server,
            parts: &parts,
            path_model,
            data,
            started,
        };
        return Box::pin(stepped_embedding(&state, request, &caller)).await;
    }
    let header = caller.headers.get("x-litellm-call-id");
    let call_id = resolve_call_id(header.and_then(|value| value.to_str().ok()));
    let redactor = &state.executor.redactor;
    let request = match parse_request(&body) {
        Ok(request) => request,
        Err(error) => return render(route_error(&error, redactor), &call_id, None, None),
    };
    let model = path_model.or_else(|| request.model.clone());
    let deployment = match read_through::route(&state, model.as_deref(), &caller, None).await {
        Ok(Ok((deployment, _))) => deployment,
        Ok(Err(error)) => return internal_message(&error.message, &call_id, None, redactor),
        Err(not_found) => return read_through::not_found_response(not_found, &call_id),
    };
    let call = RouteCall {
        id: &call_id,
        started,
        include_call_id: false,
        stepped: None,
        exit: None,
    };
    let bare = StepParts {
        attempt: None,
        failure: None,
    };
    execute(&state, request, &deployment, call, bare).await
}

async fn execute(
    state: &EmbeddingState,
    mut request: EmbeddingRequest,
    deployment: &ChatDeployment,
    mut call: RouteCall<'_>,
    parts: StepParts,
) -> Response {
    let requested = request.model.clone();
    let redactor = &state.executor.redactor;
    let pending = match Box::pin(looked_up(parts.attempt, &mut request)).await {
        Lookup::Answered(hit) => {
            let served = Served {
                answer: hit,
                logged: Logged::CacheHit,
            };
            return Box::pin(answered(served, requested, deployment, call, redactor)).await;
        }
        Lookup::Call(kept) => kept,
    };
    let dispatch_request = DispatchEmbeddingRequest {
        call_id: call.id.to_owned(),
        model_id: deployment.model_id.clone(),
        request: Box::new(request),
        calls: Arc::clone(&state.calls),
    };
    match dispatch_embedding(&state.dispatch, dispatch_request, call.stepped.as_mut()).await {
        Ok(result) => {
            let served = finished(pending, result);
            Box::pin(answered(served, requested, deployment, call, redactor)).await
        }
        Err(CallFailure::Call(error)) => {
            let failed = call_failed(error, deployment, call, parts.failure, redactor);
            Box::pin(failed).await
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
