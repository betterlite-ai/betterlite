use std::collections::BTreeMap;

use axum::extract::Request;
use axum::http::header::{HeaderName, HeaderValue};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_body::JsonObject;
use betterlite_error::proxy_exception::ProxyException as ResponseException;
use bytes::Bytes;

use crate::guardrails::callback_caps::errors::ProxyException;
use crate::passthrough_route_factory::state::{PassThroughState, set_passthrough_state};
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::sso_login_entry::response::proxy_exception;

// B3600's two state keys: the parsed object for the relay's hooks, and the exact bytes that were signed
pub(super) fn set_state(request: &mut Request, body: JsonObject, raw: Vec<u8>) {
    set_passthrough_state(
        request.extensions_mut(),
        PassThroughState {
            custom_body: Some(body.into_iter().collect()),
            raw_body: Some(Bytes::from(raw)),
            deployment_model_info: None,
        },
    );
}

// B3615's handler call, with the pass-through exception answered the way every pass-through route answers it
pub(super) async fn relay_to_routes(
    routes: &dyn PassThroughRoutes,
    params: PassThroughRouteParams,
    request: &mut Request,
    response: Response,
    auth: &UserAPIKeyAuth,
) -> Response {
    let call = EndpointCall {
        request,
        response,
        auth,
        subpath: None,
    };
    match routes.call_route(params, call).await {
        Ok(response) => response,
        Err(exception) => exception_response(&exception),
    }
}

// openai_exception_handler: {"error": ...} at the exception's code, with the exception's headers copied over
fn exception_response(exception: &ProxyException) -> Response {
    let mapped = ResponseException {
        message: exception.message.clone(),
        error_type: exception.error_type.clone(),
        param: exception.param.clone(),
        code: exception.code.clone(),
        openai_code: None,
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    };
    let mut response = proxy_exception(&mapped);
    for (name, value) in &exception.headers {
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) {
            response.headers_mut().insert(header_name, header_value);
        }
    }
    response
}
