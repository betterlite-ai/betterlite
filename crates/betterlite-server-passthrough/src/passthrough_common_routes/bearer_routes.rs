use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::HeaderValue;
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use super::helpers::{
    DEFAULT_COHERE_BASE, DEFAULT_MISTRAL_BASE, DEFAULT_OPENROUTER_BASE, DEFAULT_TYPESAFE_BASE,
    authorization_header, bearer_value, environment_base, is_url_streaming, openrouter_api_root,
    provider_target,
};
use super::router::{CommonRoutesDeps, call_route, route_params};
use crate::passthrough_openai_routes::helpers::{MISSING_AUTHENTICATION, internal_error};

// cohere_proxy_route
pub(super) async fn cohere_route(
    State(deps): State<Arc<CommonRoutesDeps>>,
    Path(endpoint): Path<String>,
    request: Request,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    let base = environment_base(
        deps.credentials.environment.as_ref(),
        "COHERE_API_BASE",
        DEFAULT_COHERE_BASE,
    );
    let target = match provider_target(&deps, &base, &endpoint) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let api_key = deps.credentials.get_credentials("cohere", None);
    let headers = match authorization_header(&bearer_value(api_key.as_ref())) {
        Ok(headers) => headers,
        Err(response) => return response,
    };
    let streaming = is_url_streaming(&target);
    let params = route_params(endpoint, target, headers, streaming, None);
    call_route(deps.handler.as_ref(), params, request, &key).await
}

// mistral_proxy_route: the streaming flag comes from the request body
pub(super) async fn mistral_route(
    State(deps): State<Arc<CommonRoutesDeps>>,
    Path(endpoint): Path<String>,
    mut request: Request,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    let base = environment_base(
        deps.credentials.environment.as_ref(),
        "MISTRAL_API_BASE",
        DEFAULT_MISTRAL_BASE,
    );
    let target = match provider_target(&deps, &base, &endpoint) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let api_key = deps.credentials.get_credentials("mistral", None);
    let streaming = match deps.streaming.is_streaming(&mut request).await {
        Ok(streaming) => streaming,
        Err(response) => return response,
    };
    let headers = match authorization_header(&bearer_value(api_key.as_ref())) {
        Ok(headers) => headers,
        Err(response) => return response,
    };
    let params = route_params(endpoint, target, headers, streaming, None);
    call_route(deps.handler.as_ref(), params, request, &key).await
}

// typesafe_proxy_route
pub(super) async fn typesafe_route(
    State(deps): State<Arc<CommonRoutesDeps>>,
    Path(endpoint): Path<String>,
    request: Request,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    let base = environment_base(
        deps.credentials.environment.as_ref(),
        "TYPESAFE_API_BASE",
        DEFAULT_TYPESAFE_BASE,
    );
    let target = match provider_target(&deps, &base, &endpoint) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let api_key = deps.credentials.get_credentials("typesafe", None);
    let mut headers = match authorization_header(&bearer_value(api_key.as_ref())) {
        Ok(headers) => headers,
        Err(response) => return response,
    };
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let params = route_params(
        endpoint,
        target,
        headers,
        false,
        Some("typesafe".to_owned()),
    );
    call_route(deps.handler.as_ref(), params, request, &key).await
}

// openrouter_proxy_route: the base loses one trailing slash and one /v1 before the path join
pub(super) async fn openrouter_route(
    State(deps): State<Arc<CommonRoutesDeps>>,
    Path(endpoint): Path<String>,
    request: Request,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    let base = environment_base(
        deps.credentials.environment.as_ref(),
        "OPENROUTER_API_BASE",
        DEFAULT_OPENROUTER_BASE,
    );
    let api_root = openrouter_api_root(&base);
    let target = match provider_target(&deps, &api_root, &endpoint) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let api_key = deps.credentials.get_credentials("openrouter", None);
    let mut headers = match authorization_header(&bearer_value(api_key.as_ref())) {
        Ok(headers) => headers,
        Err(response) => return response,
    };
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let params = route_params(
        endpoint,
        target,
        headers,
        false,
        Some("openrouter".to_owned()),
    );
    call_route(deps.handler.as_ref(), params, request, &key).await
}
