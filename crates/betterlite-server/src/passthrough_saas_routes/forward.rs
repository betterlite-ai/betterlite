use axum::body::Body;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::http::header::{HeaderName, HeaderValue};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};

use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::routes::PassThroughRoutes as _;
use crate::saml_entrypoints::error::internal_error;
use crate::sso_login_entry::response::proxy_exception;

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
        Err(exception) => proxy_exception(&exception),
    }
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
pub(crate) fn header_value(name: HeaderName, value: &str) -> Result<HeaderValue, Response> {
    HeaderValue::from_str(value).map_err(|error| {
        tracing::error!(%error, %name, "the pass-through credential is not a valid header value");
        internal_error()
    })
}
