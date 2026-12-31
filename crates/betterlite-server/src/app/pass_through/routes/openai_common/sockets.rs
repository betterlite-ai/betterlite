use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::passthrough_websocket::Settings;
use betterlite_models::source::CatalogStore;
use betterlite_server_passthrough::passthrough_common_routes::alias::openai_alias_route;
use betterlite_server_passthrough::passthrough_common_routes::router::CommonRoutesDeps;
use betterlite_server_passthrough::passthrough_deepgram_ws::{
    DeepgramDeps, ModelAuth, ModelSocketAuth, deepgram_listen_route,
};
use betterlite_server_passthrough::passthrough_openai_routes::helpers::is_websocket_upgrade;
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    ModelAllowlistPort, RouteSocket, SocketAuth, SocketRoute, SocketServePort, WebSocketRelayPort,
};
use betterlite_server_passthrough::passthrough_openai_routes::websocket::{
    OpenAiWebSocketDeps, openai_websocket_route,
};

use crate::error_body::json_error;

const MISSING_AUTHENTICATION: &str = "the request was not authenticated";

pub struct SocketRoutes {
    pub common: Arc<CommonRoutesDeps>,
    pub sockets: Arc<dyn SocketServePort>,
    pub relay: Arc<dyn WebSocketRelayPort>,
    pub allowlists: Arc<dyn ModelAllowlistPort>,
    pub settings: Settings,
    pub catalog: Arc<CatalogStore>,
}

// Starlette tells a WebSocket scope from an HTTP one on /openai_passthrough; axum's one GET handler reads the upgrade headers
pub fn socket_router(deps: Arc<SocketRoutes>) -> Router {
    Router::new()
        .route("/openai_passthrough/{*endpoint}", get(openai_passthrough))
        .route("/deepgram/listen", get(deepgram_listen))
        .route("/deepgram/v1/listen", get(deepgram_listen))
        .with_state(deps)
}

async fn openai_passthrough(
    State(deps): State<Arc<SocketRoutes>>,
    Path(endpoint): Path<String>,
    request: Request,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return unauthenticated();
    };
    if !is_websocket_upgrade(&request) {
        return openai_alias_route(&deps.common, &endpoint, request, &key).await;
    }
    let sockets = Arc::clone(&deps.sockets);
    let route: SocketRoute = Box::new(move |socket, served| {
        Box::pin(async move { openai_socket(&deps, &endpoint, socket, served).await })
    });
    sockets
        .serve(request, SocketAuth::Key(Box::new(key)), route)
        .await
}

async fn openai_socket(
    deps: &SocketRoutes,
    endpoint: &str,
    socket: Arc<dyn RouteSocket>,
    served: Option<UserAPIKeyAuth>,
) -> Response {
    let websocket = OpenAiWebSocketDeps {
        relay: deps.relay.as_ref(),
        credentials: deps.common.credentials.as_ref(),
        settings: &deps.settings,
        allowlists: deps.allowlists.as_ref(),
    };
    Box::pin(openai_websocket_route(socket, served, endpoint, websocket)).await
}

// the key auth stage already checked the key against the model the listen query asks for
async fn deepgram_listen(State(deps): State<Arc<SocketRoutes>>, request: Request) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return unauthenticated();
    };
    let sockets = Arc::clone(&deps.sockets);
    let route: SocketRoute = Box::new(move |socket, served| {
        Box::pin(async move {
            let listen = DeepgramDeps {
                sockets: Arc::clone(&deps.sockets),
                auth: Arc::new(ServedKey(served)),
                relay: Arc::clone(&deps.relay),
                credentials: Arc::clone(&deps.common.credentials),
                catalog: Arc::clone(&deps.catalog.load().catalog),
            };
            deepgram_listen_route(socket, &listen).await
        })
    });
    sockets
        .serve(request, SocketAuth::Key(Box::new(key)), route)
        .await
}

// deepgram_listen_user_api_key_auth's answer, which the socket port hands over as the served key
pub struct ServedKey(pub Option<UserAPIKeyAuth>);

#[async_trait]
impl ModelSocketAuth for ServedKey {
    async fn authenticate(&self, _socket: &dyn RouteSocket, _model: &str) -> ModelAuth {
        self.0
            .clone()
            .map_or(ModelAuth::Closed, |key| ModelAuth::Key(Box::new(key)))
    }
}

fn unauthenticated() -> Response {
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        MISSING_AUTHENTICATION,
        "internal_server_error",
        "500",
    )
}
