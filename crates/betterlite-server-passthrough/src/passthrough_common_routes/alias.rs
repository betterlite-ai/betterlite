use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use super::router::CommonRoutesDeps;
use crate::passthrough_openai_routes::helpers::{MISSING_AUTHENTICATION, internal_error};
use crate::passthrough_openai_routes::{OpenAiProxyRouteArgs, openai_proxy_route};

pub(super) async fn openai_passthrough(
    State(deps): State<Arc<CommonRoutesDeps>>,
    Path(endpoint): Path<String>,
    request: Request,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    openai_alias_route(&deps, &endpoint, request, &key).await
}

// openai_passthrough_route calls B3628's openai_proxy_route with the same endpoint; B8606 calls this for GET too
pub async fn openai_alias_route(
    deps: &CommonRoutesDeps,
    endpoint: &str,
    request: Request,
    key: &UserAPIKeyAuth,
) -> Response {
    openai_proxy_route(OpenAiProxyRouteArgs {
        endpoint,
        request,
        response: Response::new(Body::empty()),
        key,
        handler: Arc::clone(&deps.handler),
        credentials: deps.credentials.as_ref(),
    })
    .await
}
