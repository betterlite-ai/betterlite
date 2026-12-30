use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{FromRequestParts as _, Request};
use axum::response::{IntoResponse as _, Response};
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    RouteSocket, SocketAuth, SocketRoute, SocketServePort,
};
use futures_util::FutureExt as _;
use http::StatusCode;

use super::deps::HeldReservation;
use crate::app::pass_through::sockets::client::AxumClientSocket;
use crate::app::pass_through::sockets::serve_client_socket;
use crate::state::ServerState;

pub struct AxumSocketServe;

#[async_trait]
impl SocketServePort for AxumSocketServe {
    async fn serve(&self, request: Request, auth: SocketAuth, route: SocketRoute) -> Response {
        let (mut parts, _body) = request.into_parts();
        // the socket keeps key auth's reservation until it closes, not just until the 101 goes out
        let server = parts.extensions.get::<Arc<ServerState>>();
        let held = server.map(|found| HeldReservation::take(&parts.extensions, found));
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
            Box::pin(route(route_socket, key).inspect(move |_answer| drop(held)))
        })
        .await
    }
}
