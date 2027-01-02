use std::sync::Arc;

use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::embedding::{EmbeddingFailure, EmbeddingRoute};
use betterlite_logging::logging_failure::FailureReport;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::embedding::EmbeddingError;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;

use crate::api::llm_api_exception::convert::{Raised, RouteCallError};
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, PlainFailure, handle_llm_api_exception,
};
use crate::app::inference::failure_logging::{FailureExit, call_exception};
use crate::app::inference::router_calls::text_executors::EMBEDDING;
use crate::failure_hook::ports::FailureLogging;
use crate::messages_call::MessagesCallError;
use crate::pre_call::failure::PreCallError;
use crate::routes::chat::call_hooks::failure::{exception, exception_response, failure_call_id};
use crate::routes::chat::call_hooks::{Hooked, RouteCall};
use crate::routes::chat::headers::failure_headers;
use crate::server::chat_setup::provider_call::CallError;
use crate::server::logging_start::SuccessInputsError;
use crate::state::ServerState;

use super::{EmbeddingState, failed_route, render};

// a stepped call's failure exit, and the server whose settings shape what _handle_llm_api_exception answers
pub(super) struct StepFailure {
    exit: Arc<FailureExit>,
    server: Arc<ServerState>,
}

// what the handler held when it raised; a pre-call rejection raises before the request has a logging object
struct FailedCall<'call> {
    key: &'call UserAPIKeyAuth,
    data: JsonMap,
    call_id: &'call str,
    model_id: Option<&'call str>,
    logging: Option<Arc<dyn FailureLogging>>,
    redactor: &'call Redactor,
    include_call_id: bool,
}

// the route's failure exit, built by its first stepped request and shared by every later one
pub(super) async fn step_failure(
    state: &EmbeddingState,
    server: &Arc<ServerState>,
) -> Result<StepFailure, SuccessInputsError> {
    let exit = state
        .failure
        .get_or_try_init(|| async { FailureExit::for_server(server).map(Arc::new) })
        .await?;
    Ok(StepFailure {
        exit: Arc::clone(exit),
        server: Arc::clone(server),
    })
}

// aembedding's except branch logs the failed call on the request's state, then _handle_llm_api_exception answers it; a bare request answers the route's failure
pub(super) async fn call_failed(
    error: DispatchError,
    deployment: &ChatDeployment,
    call: RouteCall<'_>,
    step_exit: Option<StepFailure>,
    redactor: &Redactor,
) -> Response {
    let upstream = if let DispatchError::Embedding {
        source: EmbeddingFailure::Route(EmbeddingError::Provider { response }),
    } = &error
    {
        response.body.clone()
    } else {
        Vec::new()
    };
    let route = failed_route(error, redactor);
    let (Some(step), Some(failure)) = (call.stepped, step_exit) else {
        return render(route, call.id, Some(deployment), None);
    };
    let report = FailureReport {
        exception: Arc::new(call_exception(
            &route.message,
            Some(route.failure.status),
            &upstream,
        )),
        traceback: String::new(),
        start_time: None,
        // the instant the model call failed, stamped before a pending during-call hook was awaited
        end_time: Some(step.answered_at),
    };
    failure.exit.log_call(&step.logging, report).await;
    let failed = FailedCall {
        key: &step.hooks.key,
        data: step.data,
        call_id: call.id,
        model_id: Some(deployment.model_id.as_str()),
        logging: Some(failure.exit.logging(&step.logging)),
        redactor,
        include_call_id: call.include_call_id,
    };
    let caught = LlmApiFailure::Other(Box::new(plain_failure(route, call.id, deployment)));
    Box::pin(route_step(caught, failed, &failure)).await
}

// a pre-call rejection has no logging object yet, so the failure hook builds one as LiteLLM's no-object branch does
pub(super) async fn pre_call_failed(
    state: &EmbeddingState,
    error: PreCallError,
    key: &UserAPIKeyAuth,
    server: &Arc<ServerState>,
) -> Response {
    let sections = &server.config.sections;
    let include = sections.error_body_call_id.include_call_id_in_error_body;
    let failure = match step_failure(state, server).await {
        Ok(failure) => failure,
        Err(setup) => return exception_response(&exception(setup.to_string(), 500), None, include),
    };
    let call_id = failure_call_id(&error);
    let failed = FailedCall {
        key,
        data: error.data,
        call_id: &call_id,
        model_id: None,
        logging: None,
        redactor: &state.executor.redactor,
        include_call_id: include,
    };
    let caught = LlmApiFailure::from(error.failure);
    Box::pin(route_step(caught, failed, &failure)).await
}

// _handle_llm_api_exception over the request data, raised as openai_exception_handler answers what it returns
async fn route_step(
    caught: LlmApiFailure,
    failed: FailedCall<'_>,
    failure: &StepFailure,
) -> Response {
    let server = &failure.server;
    let call = FailureCall {
        key: failed.key,
        data: failed.data,
        call_id: Some(failed.call_id),
        model_id: failed.model_id,
        version: None,
        redactor: failed.redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: server.config.sections.detailed_timing,
        logging: failed.logging,
    };
    let proxy_logging = &failure.exit.proxy_logging;
    match Box::pin(handle_llm_api_exception(caught, call, proxy_logging)).await {
        LlmApiAnswer::Proxy(raised) => {
            exception_response(&raised, Some(failed.call_id), failed.include_call_id)
        }
        LlmApiAnswer::Status(status) => status.into_response(),
    }
}

// the attributes _handle_llm_api_exception reads off the embedding failure; its headers are the ones the route's own failure answer carries
fn plain_failure(
    route: EmbeddingRoute,
    call_id: &str,
    deployment: &ChatDeployment,
) -> PlainFailure {
    let upstream = route.upstream_headers.as_ref();
    let headers = failure_headers(None, upstream, call_id, Some(deployment));
    let mut plain = PlainFailure::from(Raised {
        status: Some(route.failure.status),
        message: route.message,
    });
    plain.error_type = Some(route.failure.error_type);
    plain.param = route.failure.param;
    plain.headers = flatten_headers(&headers).into_iter().collect();
    plain
}

impl StepFailure {
    pub(super) async fn routed(
        &self,
        error: MessagesCallError,
        step: Hooked,
        id: &str,
        model_id: Option<&str>,
    ) -> Response {
        let server = &self.server;
        let sections = &server.config.sections;
        let call = FailureCall {
            key: &step.hooks.key,
            data: step.data,
            call_id: Some(id),
            model_id,
            version: Some(env!("CARGO_PKG_VERSION")),
            redactor: &server.executor.redactor,
            notices: &server.proxy_diagnostics.notices,
            timing: sections.detailed_timing,
            logging: Some(self.exit.logging(&step.logging)),
        };
        let caught = LlmApiFailure::from(RouteCallError {
            route_type: EMBEDDING,
            error,
        });
        let handler = handle_llm_api_exception(caught, call, &self.exit.proxy_logging);
        let reply = Box::pin(handler).await;
        reply.response(sections.error_body_call_id.include_call_id_in_error_body)
    }
}

pub(super) fn embedding_port_failure(error: CallError<EmbeddingError>) -> EmbeddingFailure {
    match error {
        CallError::Route(route) => EmbeddingFailure::Route(route),
        CallError::Operation { source } => EmbeddingFailure::Internal {
            message: source.to_string(),
        },
        CallError::Mismatched => EmbeddingFailure::Mismatched,
    }
}
