use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::HeaderMap;
use axum::response::Response;
use secrecy::SecretString;

use super::helpers::{
    DEFAULT_GEMINI_BASE, GEMINI_MISSING_KEY, environment_base, gemini_caller_key,
    gemini_query_params, is_url_streaming, provider_target,
};
use super::ports::QueryRouteParams;
use super::router::{CommonRoutesDeps, route_params};
use crate::passthrough_openai_routes::helpers::internal_error;
use crate::passthrough_openai_routes::ports::RouteCall;

// gemini_proxy_route: the caller's key authenticates through B052 before the upstream key is read
pub(super) async fn gemini_route(
    State(deps): State<Arc<CommonRoutesDeps>>,
    Path(endpoint): Path<String>,
    mut request: Request,
) -> Response {
    let auth_value = match gemini_caller_key(&request) {
        Some(key) => SecretString::from(format!("Bearer {key}")),
        None => SecretString::from("Bearer None".to_owned()),
    };
    let key = match deps.key_auth.authenticate(&auth_value, &mut request).await {
        Ok(key) => key,
        Err(response) => return response,
    };
    let base = environment_base(
        deps.credentials.environment.as_ref(),
        "GEMINI_API_BASE",
        DEFAULT_GEMINI_BASE,
    );
    let target = match provider_target(&deps, &base, &endpoint) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let Some(api_key) = deps.credentials.get_credentials("gemini", None) else {
        return internal_error(GEMINI_MISSING_KEY);
    };
    let query_params = gemini_query_params(request.uri().query(), &api_key);
    let streaming = is_url_streaming(&target);
    let params = QueryRouteParams {
        route: route_params(
            endpoint,
            target,
            HeaderMap::new(),
            streaming,
            Some("gemini".to_owned()),
        ),
        query_params: Some(query_params),
    };
    deps.gemini_handler
        .call_route(
            params,
            RouteCall {
                request: &mut request,
                response: Response::new(Body::empty()),
                key: &key,
            },
        )
        .await
}
