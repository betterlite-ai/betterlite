use std::sync::Arc;

use async_trait::async_trait;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_ops::decisions_routes::error::DecisionsRouteError;
use betterlite_server_ops::decisions_routes::state::{
    DecisionRoute, ExceptionInput, SharedExceptionHandler,
};

use super::{VERSION, transcoded};
use crate::api::llm_api_exception::convert::RouteCallError;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, handle_llm_api_exception,
};
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure};
use crate::state::ServerState;

const CALL_ID: &str = "litellm_call_id";

// _handle_llm_api_exception over the processor's data, then the ProxyException handler's answer
pub(super) struct DecisionFailures {
    pub(super) state: Arc<ServerState>,
}

#[async_trait]
impl SharedExceptionHandler for DecisionFailures {
    async fn answer(&self, input: ExceptionInput<'_>) -> Response {
        let server = self.state.as_ref();
        let caught = raised(input.error, input.route);
        match handled(server, input.key, input.data, caught).await {
            LlmApiAnswer::Proxy(exception) => {
                let sections = &server.config.sections;
                let request = ErrorRequest {
                    method: &input.request.method,
                    path: input.request.uri.path(),
                    headers: &input.request.headers,
                    span: None,
                    span_logger: None,
                    otel_v2: false,
                    notices: &server.proxy_diagnostics.notices,
                    include_call_id_in_error_body: sections
                        .error_body_call_id
                        .include_call_id_in_error_body,
                };
                proxy_exception_response(request, ProxyFailure::Exception(&exception))
            }
            LlmApiAnswer::Status(answer) => answer.into_response(),
        }
    }
}

// the processor's self.data as the failing stage held it, with the call id common_processing_pre_call_logic stamped
async fn handled(
    server: &ServerState,
    key: &UserAPIKeyAuth,
    data: &RequestData,
    caught: LlmApiFailure,
) -> LlmApiAnswer {
    let fields = transcoded(data).unwrap_or_else(|error| {
        tracing::warn!(%error, "the failure hook gets no request data");
        JsonMap::new()
    });
    let call_id = fields
        .get(CALL_ID)
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let call = FailureCall {
        key,
        data: fields,
        call_id: call_id.as_deref(),
        model_id: None,
        version: Some(VERSION),
        redactor: &server.executor.redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: server.config.sections.detailed_timing,
    };
    handle_llm_api_exception(caught, call, &server.shared.proxy_logging).await
}

// what the route's except clause caught, in the shapes _handle_llm_api_exception tells apart
fn raised(error: DecisionsRouteError, route: DecisionRoute) -> LlmApiFailure {
    let route_type = <&'static str>::from(route.call_type());
    let message = error.to_string();
    match error {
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
        DecisionsRouteError::PreCall(failure) => LlmApiFailure::from(failure),
        DecisionsRouteError::Dispatch(failed) => LlmApiFailure::from(RouteCallError {
            route_type,
            error: generic_failure(*failed),
        }),
    }
}
