use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{HeaderName, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};

use crate::auth::auth_identity::AuthContext;
use crate::guardrails::callback_caps::errors::ProxyException;
use crate::management_effects::wrapper::default_management_auth;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::saml_entrypoints::error::internal_error;

use super::deps::SaasRouteDeps;

// create_pass_through_route's named arguments for one SaaS route, everything else left at its default
pub(crate) fn route_params(
    endpoint: String,
    target: String,
    custom_headers: HeaderMap,
    custom_llm_provider: Option<&str>,
    is_streaming_request: Option<bool>,
) -> PassThroughRouteParams {
    PassThroughRouteParams {
        endpoint,
        target,
        custom_headers,
        forward_headers: None,
        merge_query_params: None,
        include_subpath: None,
        cost_per_request: None,
        custom_llm_provider: custom_llm_provider.map(str::to_owned),
        is_streaming_request,
        query_params: None,
        default_query_params: None,
        guardrails: None,
        config_file_path: None,
        timeout: None,
    }
}

// the factory call, with the key the auth stage put in the extensions and its answer passed through unchanged
pub(crate) async fn forward_route(
    deps: &SaasRouteDeps,
    mut request: Request,
    params: PassThroughRouteParams,
) -> Response {
    let auth = match request_auth(&request) {
        Ok(auth) => auth,
        Err(error) => {
            tracing::error!(%error, "the authenticated key of the pass-through request could not be read");
            return internal_error();
        }
    };
    let call = EndpointCall {
        request: &mut request,
        response: Response::new(Body::empty()),
        auth: &auth,
        subpath: None,
    };
    match deps.routes.call_route(params, call).await {
        Ok(response) => response,
        Err(exception) => exception_response(&exception),
    }
}

// openai_exception_handler: its {"error": ...} body at the code's status, with the exception's headers on the answer
pub(crate) fn exception_response(exception: &ProxyException) -> Response {
    let body = ErrorResponse {
        error: ErrorObject {
            message: exception.message.clone(),
            error_type: WireField::Text(exception.error_type.clone()),
            param: exception
                .param
                .clone()
                .map_or(WireField::Null, WireField::Text),
            code: WireField::Text(exception.code.clone()),
        },
    };
    let status = exception
        .code
        .parse::<u16>()
        .ok()
        .and_then(|value| StatusCode::from_u16(value).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut answer = (status, Json(body)).into_response();
    let headers = exception.headers.iter().map(|(name, value)| {
        (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        )
    });
    for (name, value) in headers {
        if let (Ok(header_name), Ok(header_value)) = (name, value) {
            answer.headers_mut().insert(header_name, header_value);
        }
    }
    answer
}

// the key the global auth stage left, or LiteLLM's bare UserAPIKeyAuth() when the route runs without it
fn request_auth(request: &Request) -> Result<UserAPIKeyAuth, AuthError> {
    let source = request
        .extensions()
        .get::<AuthContext>()
        .and_then(|context| context.principal.source_key.0.clone());
    default_management_auth(source.as_ref())
}

// a credential becomes a request header, and a key no header can carry is an internal error
pub(crate) fn header_value(name: &HeaderName, value: &str) -> Result<HeaderValue, Box<Response>> {
    HeaderValue::from_str(value).map_err(|error| {
        tracing::error!(%error, %name, "the pass-through credential is not a valid header value");
        Box::new(internal_error())
    })
}
