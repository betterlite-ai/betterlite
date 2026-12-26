use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use secrecy::SecretString;

use super::helpers::{
    DEFAULT_GEMINI_BASE, GEMINI_MISSING_KEY, RouteResult, environment_base, gemini_caller_key,
    gemini_query_params, is_url_streaming, provider_target,
};
use super::ports::QueryRouteParams;
use super::router::CommonRoutesDeps;
use crate::passthrough_openai_routes::helpers::internal_error;
use crate::passthrough_openai_routes::ports::{RouteCall, RouteParams};

// gemini_proxy_route: the caller's key authenticates through B052 before the upstream key is read
pub(super) async fn gemini_route(
    State(deps): State<Arc<CommonRoutesDeps>>,
    Path(endpoint): Path<String>,
    mut request: Request,
) -> Response {
    let key = match authenticate_caller(&deps, &mut request).await {
        Ok(key) => key,
        Err(response) => return *response,
    };
    let environment = deps.credentials.secrets.environment.lock().await.clone();
    let base = environment_base(&environment, "GEMINI_API_BASE", DEFAULT_GEMINI_BASE);
    let target = match provider_target(&deps, &base, &endpoint) {
        Ok(target) => target,
        Err(response) => return *response,
    };
    let api_key = match deps.credentials.get_credentials("gemini", None).await {
        Ok(Some(api_key)) => api_key,
        Ok(None) => return internal_error(GEMINI_MISSING_KEY),
        Err(error) => return internal_error(&error.to_string()),
    };
    let query_params = gemini_query_params(request.uri().query(), &api_key);
    let streaming = is_url_streaming(&target);
    let params = QueryRouteParams {
        route: RouteParams {
            endpoint,
            target,
            custom_headers: HeaderMap::new(),
            is_streaming_request: streaming,
            custom_llm_provider: Some("gemini".to_owned()),
        },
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

// the caller's key in the Bearer form LiteLLM passes, authenticated through B052's port
async fn authenticate_caller(
    deps: &CommonRoutesDeps,
    request: &mut Request,
) -> RouteResult<UserAPIKeyAuth> {
    let auth_value = gemini_caller_key(request).map_or_else(
        || SecretString::from("Bearer None".to_owned()),
        |key| SecretString::from(format!("Bearer {key}")),
    );
    deps.key_auth
        .authenticate(&auth_value, request)
        .await
        .map_err(Box::new)
}
