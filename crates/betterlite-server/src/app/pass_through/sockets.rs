pub mod client;
pub mod upstream;

pub(crate) mod tests;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::response::Response;
use futures_util::future::{Either, select};
use http::StatusCode;
use http::request::Parts;
use tokio::sync::oneshot;

use self::client::AxumClientSocket;

// the future B3628's routes return; B8640's closure hands one back for each accepted socket
pub type RouteFuture = Pin<Box<dyn Future<Output = Response> + Send>>;

enum AcceptChoice {
    Accepted(Option<String>),
    Refused,
}

// axum answers the upgrade from the handler's return value, so the route future and the accept call race here
#[must_use]
pub async fn serve_client_socket<Route>(
    upgrade: WebSocketUpgrade,
    parts: Parts,
    route: Route,
) -> Response
where
    Route: FnOnce(Arc<AxumClientSocket>) -> RouteFuture + Send + 'static,
{
    let (pending, mut accept_receiver, upgraded_sender) = AxumClientSocket::pending_socket(parts);
    let socket = Arc::new(pending);
    let mut route_future = route(Arc::clone(&socket));
    let AcceptChoice::Accepted(protocol) =
        wait_for_accept(&mut route_future, &mut accept_receiver).await
    else {
        return refusal_response();
    };
    let chosen = match protocol {
        Some(name) => upgrade.protocols([name]),
        None => upgrade,
    };
    chosen.on_upgrade(move |websocket| async move {
        let delivered = upgraded_sender.send(websocket);
        let response = route_future.await;
        drop(delivered);
        drop(response);
    })
}

// a close before accept is uvicorn's 403 answer: an empty body with no close code and no reason
fn refusal_response() -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::FORBIDDEN;
    response
}

async fn wait_for_accept(
    route_future: &mut RouteFuture,
    accept_receiver: &mut oneshot::Receiver<Option<String>>,
) -> AcceptChoice {
    match select(accept_receiver, route_future).await {
        Either::Left((accepted, _route_future)) => match accepted {
            Ok(protocol) => AcceptChoice::Accepted(protocol),
            Err(_error) => AcceptChoice::Refused,
        },
        Either::Right((response, _accept_receiver)) => {
            drop(response);
            AcceptChoice::Refused
        }
    }
}
