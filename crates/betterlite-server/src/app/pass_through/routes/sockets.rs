use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{FromRequestParts as _, Request};
use axum::response::{IntoResponse as _, Response};
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    RouteSocket, SocketAuth, SocketRoute, SocketServePort,
};
use http::StatusCode;

use crate::app::pass_through::sockets::client::AxumClientSocket;
use crate::app::pass_through::sockets::serve_client_socket;

// the key layer's handshake runs B052's WebSocket auth before any route, so a bad key gets 403 before accept
pub struct AxumSocketServe;

#[async_trait]
impl SocketServePort for AxumSocketServe {
    async fn serve(&self, request: Request, auth: SocketAuth, route: SocketRoute) -> Response {
        let (mut parts, _body) = request.into_parts();
        let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
            Ok(upgrade) => upgrade,
            Err(rejection) => {
                return (StatusCode::BAD_REQUEST, rejection.body_text()).into_response();
            }
        };
        let key = match auth {
            SocketAuth::Key(key) => Some(*key),
            SocketAuth::Route => None,
        };
        serve_client_socket(upgrade, parts, move |socket: Arc<AxumClientSocket>| {
            let route_socket: Arc<dyn RouteSocket> = socket;
            route(route_socket, key)
        })
        .await
    }
}
