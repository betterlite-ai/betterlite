use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::passthrough_websocket::Settings;

use super::helpers::{MISSING_AUTHENTICATION, internal_error, is_websocket_upgrade};
use super::ports::PassThroughRoutePort;
use super::socket::{
    ModelAllowlistPort, SocketAuth, SocketRoute, SocketServePort, WebSocketRelayPort,
};
use super::websocket::{OpenAiWebSocketDeps, openai_websocket_route};
use super::{OpenAiProxyRouteArgs, openai_proxy_route};
use crate::pass_through_credentials::PassthroughEndpointRouter;

pub struct OpenAiRouterDeps {
    pub handler: Arc<dyn PassThroughRoutePort>,
    pub credentials: Arc<PassthroughEndpointRouter>,
    pub sockets: Arc<dyn SocketServePort>,
    pub relay: Arc<dyn WebSocketRelayPort>,
    pub allowlists: Arc<dyn ModelAllowlistPort>,
    pub settings: Settings,
}

pub fn openai_router(deps: OpenAiRouterDeps) -> Router {
    let state = Arc::new(deps);
    Router::new()
        .route(
            "/openai/{*endpoint}",
            get(openai_route)
                .post(openai_route)
                .put(openai_route)
                .delete(openai_route)
                .patch(openai_route),
        )
        .with_state(state)
}

async fn openai_route(
    State(deps): State<Arc<OpenAiRouterDeps>>,
    Path(endpoint): Path<String>,
    request: Request,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    if request.method() == Method::GET && is_websocket_upgrade(&request) {
        return openai_socket(deps, endpoint, request, key).await;
    }
    openai_proxy_route(OpenAiProxyRouteArgs {
        endpoint: &endpoint,
        request,
        response: Response::new(Body::empty()),
        key: &key,
        handler: Arc::clone(&deps.handler),
        credentials: deps.credentials.as_ref(),
    })
    .await
}

async fn openai_socket(
    deps: Arc<OpenAiRouterDeps>,
    endpoint: String,
    request: Request,
    key: UserAPIKeyAuth,
) -> Response {
    let sockets = Arc::clone(&deps.sockets);
    let route: SocketRoute = Box::new(move |socket, served_key| {
        Box::pin(async move {
            Box::pin(openai_websocket_route(
                socket,
                served_key,
                &endpoint,
                OpenAiWebSocketDeps {
                    relay: deps.relay.as_ref(),
                    credentials: deps.credentials.as_ref(),
                    settings: &deps.settings,
                    allowlists: deps.allowlists.as_ref(),
                },
            ))
            .await
        })
    });
    sockets
        .serve(request, SocketAuth::Key(Box::new(key)), route)
        .await
}
