use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::credentials::CredentialItem;

use super::alias::openai_passthrough;
use super::anthropic::anthropic_route;
use super::bearer_routes::{cohere_route, mistral_route, openrouter_route, typesafe_route};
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
    Router::new()
        .route(
            "/cohere/{*endpoint}",
            get(cohere_route)
                .post(cohere_route)
                .put(cohere_route)
                .delete(cohere_route)
                .patch(cohere_route),
        )
        .route(
            "/mistral/{*endpoint}",
            get(mistral_route)
                .post(mistral_route)
                .put(mistral_route)
                .delete(mistral_route)
                .patch(mistral_route),
        )
        .route(
            "/typesafe/{*endpoint}",
            get(typesafe_route)
                .post(typesafe_route)
                .put(typesafe_route)
                .delete(typesafe_route)
                .patch(typesafe_route),
        )
        .route(
            "/openrouter/{*endpoint}",
            get(openrouter_route)
                .post(openrouter_route)
                .put(openrouter_route)
                .delete(openrouter_route)
                .patch(openrouter_route),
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
