use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::credentials::CredentialItem;

use super::alias::openai_passthrough;
use super::anthropic::anthropic_route;
use super::bearer_routes::{COHERE, MISTRAL, OPENROUTER, TYPESAFE, bearer_route};
use super::cursor::cursor_route;
use super::gemini::gemini_route;
use super::ports::{
    CallerHeaderSettings, KeyAuthPort, ProviderTargetUrl, QueryRoutePort, RequestStreaming,
};
use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::passthrough_openai_routes::ports::{PassThroughRoutePort, RouteCall, RouteParams};

// the seams a common provider route needs, all supplied by B8606 from the proxy's own parts
#[derive(Clone)]
pub struct CommonRoutesDeps {
    pub handler: Arc<dyn PassThroughRoutePort>,
    pub gemini_handler: Arc<dyn QueryRoutePort>,
    pub key_auth: Arc<dyn KeyAuthPort>,
    pub target_url: Arc<dyn ProviderTargetUrl>,
    pub streaming: Arc<dyn RequestStreaming>,
    pub credentials: Arc<PassthroughEndpointRouter>,
    pub cursor_credentials: Vec<CredentialItem>,
    pub caller_headers: CallerHeaderSettings,
}

// the six provider routes plus the alias's non-GET methods; the Gemini route and the alias GET are mounted apart
pub fn common_routes_router(deps: Arc<CommonRoutesDeps>) -> Router {
    let cohere =
        |State(state): State<Arc<CommonRoutesDeps>>,
         Path(endpoint): Path<String>,
         request: Request| async move { bearer_route(&state, endpoint, request, &COHERE).await };
    let mistral = |State(state): State<Arc<CommonRoutesDeps>>,
                   Path(endpoint): Path<String>,
                   request: Request| async move {
        bearer_route(&state, endpoint, request, &MISTRAL).await
    };
    let typesafe = |State(state): State<Arc<CommonRoutesDeps>>,
                    Path(endpoint): Path<String>,
                    request: Request| async move {
        bearer_route(&state, endpoint, request, &TYPESAFE).await
    };
    let openrouter = |State(state): State<Arc<CommonRoutesDeps>>,
                      Path(endpoint): Path<String>,
                      request: Request| async move {
        bearer_route(&state, endpoint, request, &OPENROUTER).await
    };
    Router::new()
        .route(
            "/cohere/{*endpoint}",
            get(cohere)
                .post(cohere)
                .put(cohere)
                .delete(cohere)
                .patch(cohere),
        )
        .route(
            "/mistral/{*endpoint}",
            get(mistral)
                .post(mistral)
                .put(mistral)
                .delete(mistral)
                .patch(mistral),
        )
        .route(
            "/typesafe/{*endpoint}",
            get(typesafe)
                .post(typesafe)
                .put(typesafe)
                .delete(typesafe)
                .patch(typesafe),
        )
        .route(
            "/openrouter/{*endpoint}",
            get(openrouter)
                .post(openrouter)
                .put(openrouter)
                .delete(openrouter)
                .patch(openrouter),
        )
        .route(
            "/anthropic/{*endpoint}",
            get(anthropic_route)
                .post(anthropic_route)
                .put(anthropic_route)
                .delete(anthropic_route)
                .patch(anthropic_route),
        )
        .route(
            "/cursor/{*endpoint}",
            get(cursor_route)
                .post(cursor_route)
                .put(cursor_route)
                .delete(cursor_route)
                .patch(cursor_route),
        )
        .route(
            "/openai_passthrough/{*endpoint}",
            post(openai_passthrough)
                .put(openai_passthrough)
                .delete(openai_passthrough)
                .patch(openai_passthrough),
        )
        .with_state(deps)
}

// LiteLLM gives the Gemini route no auth dependency, so it is mounted outside the auth layers
pub fn gemini_router(deps: Arc<CommonRoutesDeps>) -> Router {
    Router::new()
        .route(
            "/gemini/{*endpoint}",
            get(gemini_route)
                .post(gemini_route)
                .put(gemini_route)
                .delete(gemini_route)
                .patch(gemini_route),
        )
        .with_state(deps)
}

pub(super) fn route_params(
    endpoint: String,
    target: String,
    custom_headers: HeaderMap,
    is_streaming_request: bool,
    custom_llm_provider: Option<String>,
) -> RouteParams {
    RouteParams {
        endpoint,
        target,
        custom_headers,
        is_streaming_request,
        custom_llm_provider,
    }
}

pub(super) async fn call_route(
    handler: &dyn PassThroughRoutePort,
    params: RouteParams,
    mut request: Request,
    key: &UserAPIKeyAuth,
) -> Response {
    handler
        .call_route(
            params,
            RouteCall {
                request: &mut request,
                response: Response::new(Body::empty()),
                key,
            },
        )
        .await
}
