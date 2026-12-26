use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, ErrorContext, class_message};
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_ops::decisions_routes::error::DecisionsRouteError;
use betterlite_server_ops::decisions_routes::state::{
    DecisionRoute, ExceptionInput, SharedExceptionHandler,
};

use super::VERSION;
use crate::api::llm_api_exception::convert::RouteCallError;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, handle_llm_api_exception, logged_model_id,
};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::failure::class_failure;
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure};
use crate::state::ServerState;

const CALL_ID: &str = "litellm_call_id";

// _handle_llm_api_exception over the processor's data, then the ProxyException handler's answer
pub(super) struct DecisionFailures {
    pub(super) state: Arc<ServerState>,
}

// what _handle_llm_api_exception reads off the processor: self.data as the failing step held it and the logging object once the pre-call step made one
pub(super) struct Caught<'call> {
    pub(super) key: &'call UserAPIKeyAuth,
    pub(super) data: JsonMap,
    pub(super) logging: Option<&'call Mutex<LoggingState>>,
    pub(super) request: &'call Parts,
    pub(super) failure: LlmApiFailure,
}

#[async_trait]
impl SharedExceptionHandler for DecisionFailures {
    async fn answer(&self, input: ExceptionInput<'_>) -> Response {
        let (data, failure) = raised(input.error, input.route, input.data);
        let caught = Caught {
            key: input.key,
            data,
            logging: input.logging,
            request: input.request,
            failure,
        };
        answered(&self.state, caught).await
    }
}

// the one failure path of the decisions routes, which dispatch takes for route_request's exceptions too
pub(super) async fn answered(server: &ServerState, caught: Caught<'_>) -> Response {
    let call_id = caught
        .data
        .get(CALL_ID)
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let model_id = caught
        .logging
        .and_then(|state| logged_model_id(&state.lock().unwrap_or_else(PoisonError::into_inner)));
    let call = FailureCall {
        key: caught.key,
        data: caught.data,
        call_id: call_id.as_deref(),
        model_id: model_id.as_deref(),
        version: Some(VERSION),
        redactor: &server.executor.redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: server.config.sections.detailed_timing,
        logging: None,
    };
    let handled =
        handle_llm_api_exception(caught.failure, call, &server.shared.proxy_logging).await;
    respond(server, caught.request, handled)
}

// a raised ProxyException goes through the proxy's exception handler, an HTTPException answers as FastAPI does
fn respond(server: &ServerState, request: &Parts, handled: LlmApiAnswer) -> Response {
    match handled {
        LlmApiAnswer::Proxy(exception) => {
            let failed = ErrorRequest {
                method: &request.method,
                path: request.uri.path(),
                headers: &request.headers,
                span: None,
                span_logger: None,
                otel_v2: false,
                notices: &server.proxy_diagnostics.notices,
                include_call_id_in_error_body: server
                    .config
                    .sections
                    .error_body_call_id
                    .include_call_id_in_error_body,
            };
            proxy_exception_response(failed, ProxyFailure::Exception(&exception))
        }
        LlmApiAnswer::Status(answer) => answer.into_response(),
    }
}

// what the route's except clause caught, in the shapes _handle_llm_api_exception tells apart, with self.data as the failing stage held it
fn raised(
    error: DecisionsRouteError,
    route: DecisionRoute,
    data: &RequestData,
) -> (JsonMap, LlmApiFailure) {
    let route_type = <&'static str>::from(route.call_type());
    let message = error.to_string();
    let failure = match error {
        // _invalid_request raises litellm.BadRequestError with the body's model and an empty provider
        DecisionsRouteError::InvalidRequest { model, .. } => {
            let context = ErrorContext {
                message,
                model: Some(model),
                provider: Some(String::new()),
                max_retries: None,
                num_retries: None,
                body_type: None,
                body_param: None,
                body_code: None,
            };
            let class = ErrorClass::BadRequest(Box::new(ResponseDetails::from(context)));
            LlmApiFailure::from(RouteCallError {
                route_type,
                error: class_failure(&class),
            })
        }
        DecisionsRouteError::Pipeline(hook) => LlmApiFailure::from(hook),
        // common_processing_pre_call_logic stamped the call id into this data before the hook refused
        DecisionsRouteError::PreCall {
            failure,
            data: stamped,
        } => {
            return (*stamped, LlmApiFailure::from(failure));
        }
        DecisionsRouteError::Class(class) => LlmApiFailure::from(RouteCallError {
            route_type,
            error: class_failure(&class),
        }),
    };
    (request_fields(data), failure)
}

fn request_fields(data: &RequestData) -> JsonMap {
    converted(data).unwrap_or_else(|class| {
        let error = class_message(&class);
        tracing::warn!(%error, "the failure hook gets no request data");
        JsonMap::new()
    })
}
