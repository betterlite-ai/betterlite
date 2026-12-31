use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{MatchedPath, Request};
use axum::response::Response;
use betterlite_server_passthrough::passthrough_openai_routes::socket::SocketServePort;
use betterlite_server_passthrough::passthrough_vertex_live::registration::{
    LiveHttpPort, LiveRouteDeps, vertex_live_router,
};
use betterlite_server_passthrough::passthrough_vertex_live::{
    LiveFailurePort, LiveModelPort, VertexLiveDeps,
};
use tower::ServiceExt as _;

use crate::app::pass_through::ports::live::{LiveFailureAdapter, LiveModelAdapter};
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::app::pass_through::routes::sockets::SocketPorts;

// FastAPI matches the websocket route only for an upgrade, so every HTTP request on the path is /vertex_ai/{endpoint:path} with "live"
pub(super) struct LiveHttpAdapter {
    pub(super) vertex: Router,
}

#[async_trait]
impl LiveHttpPort for LiveHttpAdapter {
    // the Vertex router matches the path again and sets its own MatchedPath, which axum wants absent before
    async fn forward(&self, mut request: Request) -> Response {
        request.extensions_mut().remove::<MatchedPath>();
        self.vertex
            .clone()
            .oneshot(request)
            .await
            .unwrap_or_else(|never| match never {})
    }
}

// one VertexLiveDeps per mount, over the credential router the HTTP routes' CredentialAdapter reads
pub(super) fn live_deps(ps: &PassThroughState) -> VertexLiveDeps {
    let ports = &ps.ports;
    let models: Arc<dyn LiveModelPort> = Arc::<LiveModelAdapter>::clone(&ports.live.models);
    let failures: Arc<dyn LiveFailurePort> = Arc::<LiveFailureAdapter>::clone(&ports.live.failures);
    VertexLiveDeps {
        credentials: Arc::clone(&ports.credentials.router),
        tokens: Arc::clone(&ports.live.tokens),
        model_cost: Arc::clone(&ps.model_cost),
        relay: Arc::clone(&ps.relay),
        models: Some(models),
        failures,
    }
}

pub(super) fn live_router(ps: &PassThroughState, vertex: Router) -> Router {
    let sockets: Arc<dyn SocketServePort> = Arc::<SocketPorts>::clone(&ps.sockets);
    vertex_live_router(LiveRouteDeps {
        live: Arc::new(live_deps(ps)),
        sockets,
        http: Arc::new(LiveHttpAdapter { vertex }),
    })
}
