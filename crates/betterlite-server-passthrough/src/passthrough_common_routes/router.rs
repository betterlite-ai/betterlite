use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::handler::Handler;
use axum::routing::{MethodRouter, get, post};
use betterlite_config::credentials::CredentialItem;

use super::alias::openai_passthrough;
use super::anthropic::anthropic_route;
use super::bearer_routes::{BearerRouteSpec, COHERE, MISTRAL, OPENROUTER, TYPESAFE, bearer_route};
use super::cursor::cursor_route;
use super::gemini::gemini_route;
use super::ports::{
    CallerHeaderSettings, KeyAuthPort, ProviderTargetUrl, QueryRoutePort, RequestStreaming,
};
use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::passthrough_openai_routes::ports::PassThroughRoutePort;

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
        .route("/cohere/{*endpoint}", bearer_methods(&COHERE))
        .route("/mistral/{*endpoint}", bearer_methods(&MISTRAL))
        .route("/typesafe/{*endpoint}", bearer_methods(&TYPESAFE))
        .route("/openrouter/{*endpoint}", bearer_methods(&OPENROUTER))
        .route("/anthropic/{*endpoint}", five_methods(anthropic_route))
        .route("/cursor/{*endpoint}", five_methods(cursor_route))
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
        .route("/gemini/{*endpoint}", five_methods(gemini_route))
        .with_state(deps)
}

// one bearer provider's five methods, each relaying with that provider's spec
fn bearer_methods(spec: &'static BearerRouteSpec) -> MethodRouter<Arc<CommonRoutesDeps>> {
    five_methods(
        move |State(state): State<Arc<CommonRoutesDeps>>,
              Path(endpoint): Path<String>,
              request: Request| async move {
            bearer_route(&state, endpoint, request, spec).await
        },
    )
}

// api_route's method list: every one of the five reaches the same handler
fn five_methods<H, T, S>(handler: H) -> MethodRouter<S>
where
    H: Handler<T, S>,
    T: 'static,
    S: Clone + Send + Sync + 'static,
{
    get(handler.clone())
        .post(handler.clone())
        .put(handler.clone())
        .delete(handler.clone())
        .patch(handler)
}
