use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::any;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use url::form_urlencoded;

use super::{LIVE_ENDPOINT, VertexLiveArgs, VertexLiveDeps, vertex_live_route};
use crate::passthrough_openai_routes::helpers::{
    MISSING_AUTHENTICATION, internal_error, is_websocket_upgrade,
};
use crate::passthrough_openai_routes::socket::{
    RouteSocket, SocketAuth, SocketRoute, SocketServePort,
};
use crate::passthrough_openai_routes::websocket::close_socket;

// LiteLLM falls through to the HTTP Vertex route here; the binding serves B3623's vertex_aiplatform_route with the endpoint "live"
#[async_trait]
pub trait LiveHttpPort: Send + Sync {
    async fn forward(&self, request: Request) -> Response;
}

pub struct LiveRouteDeps {
    pub live: Arc<VertexLiveDeps>,
    pub sockets: Arc<dyn SocketServePort>,
    pub http: Arc<dyn LiveHttpPort>,
}

// axum lets this static path win over the /vertex_ai/{*endpoint} capture, so every method is taken and the HTTP ones handed back
#[must_use]
pub fn vertex_live_router(deps: LiveRouteDeps) -> Router {
    Router::new()
        .route(LIVE_ENDPOINT, any(live_entry))
        .with_state(Arc::new(deps))
}

async fn live_entry(State(deps): State<Arc<LiveRouteDeps>>, request: Request) -> Response {
    if request.method() != Method::GET || !is_websocket_upgrade(&request) {
        return deps.http.forward(request).await;
    }
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    let args = live_args(request.uri().query().unwrap_or_default());
    let live = Arc::clone(&deps.live);
    let route: SocketRoute = Box::new(move |socket, served_key| {
        Box::pin(async move { Box::pin(serve_live(&live, &args, socket, served_key)).await })
    });
    deps.sockets
        .serve(request, SocketAuth::Key(Box::new(key)), route)
        .await
}

async fn serve_live(
    live: &VertexLiveDeps,
    args: &VertexLiveArgs,
    socket: Arc<dyn RouteSocket>,
    key: Option<UserAPIKeyAuth>,
) -> Response {
    let Some(auth) = key else {
        close_socket(&*socket, 1011, MISSING_AUTHENTICATION).await;
        return Response::new(Body::empty());
    };
    // an exception that escapes the route is Starlette's 1011 close with no reason
    if let Err(error) = vertex_live_route(live, args, &*socket, &auth).await {
        tracing::warn!(%error, "the Vertex Live route failed after accept");
        close_socket(&*socket, 1011, "").await;
    }
    Response::new(Body::empty())
}

// FastAPI reads a scalar query parameter from its last repeat
pub(crate) fn live_args(query: &str) -> VertexLiveArgs {
    let mut args = VertexLiveArgs {
        model: None,
        vertex_project: None,
        vertex_location: None,
    };
    for (name, value) in form_urlencoded::parse(query.as_bytes()) {
        match &*name {
            "model" => args.model = Some(value.into_owned()),
            "vertex_project" => args.vertex_project = Some(value.into_owned()),
            "vertex_location" => args.vertex_location = Some(value.into_owned()),
            _ => {}
        }
    }
    args
}
