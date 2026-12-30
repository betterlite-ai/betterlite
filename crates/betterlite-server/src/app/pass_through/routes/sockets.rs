use std::collections::HashMap;
use std::ptr::from_ref;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{FromRequestParts as _, Request};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    ClientSocket, RouteSocket, SocketAuth, SocketRoute, SocketServePort, WebSocketArgs,
    WebSocketRelayPort,
};
use http::StatusCode;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::deps::runtime::shared_runtime;
use super::deps::{HeldReservation, RequestRoutes};
use crate::app::pass_through::sockets::client::AxumClientSocket;
use crate::app::pass_through::sockets::serve_client_socket;
use crate::app::pass_through::sockets::upstream::TungsteniteConnector;
use crate::pass_through_lifecycle::websocket::{
    WebSocketArgs as RelayArgs, WebSocketDeps, WebSocketRelay,
};
use crate::state::ServerState;

pub struct AxumSocketServe;

pub struct SocketPorts {
    pub(super) routes: Arc<RequestRoutes>,
    pub(super) sessions: Sessions,
    pub(super) capacity: Arc<Semaphore>,
}

pub(super) type Sessions = Arc<Mutex<HashMap<usize, Arc<Session>>>>;

pub(super) struct Session {
    socket: Arc<AxumClientSocket>,
    held: Option<HeldReservation>,
}

struct Registration {
    sessions: Sessions,
    id: usize,
    _slot: OwnedSemaphorePermit,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}

#[async_trait]
impl SocketServePort for SocketPorts {
    async fn serve(&self, mut request: Request, auth: SocketAuth, route: SocketRoute) -> Response {
        let pool = (Arc::clone(&self.sessions), Arc::clone(&self.capacity));
        request.extensions_mut().insert(pool);
        request
            .extensions_mut()
            .insert(Arc::clone(&self.routes.server));
        AxumSocketServe.serve(request, auth, route).await
    }
}

#[async_trait]
impl SocketServePort for AxumSocketServe {
    async fn serve(&self, request: Request, auth: SocketAuth, route: SocketRoute) -> Response {
        let (mut parts, _body) = request.into_parts();
        let pool = parts.extensions.remove::<(Sessions, Arc<Semaphore>)>();
        let (sessions, capacity) =
            pool.unwrap_or_else(|| (Sessions::default(), Arc::new(Semaphore::new(1))));
        let Ok(slot) = capacity.try_acquire_owned() else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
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
            let registration = Registration::track(sessions, slot, Arc::clone(&socket), held);
            let route_socket: Arc<dyn RouteSocket> = socket;
            Box::pin(async move {
                let response = route(route_socket, key).await;
                drop(registration);
                response
            })
        })
        .await
    }
}

impl Registration {
    fn track(
        sessions: Sessions,
        slot: OwnedSemaphorePermit,
        socket: Arc<AxumClientSocket>,
        held: Option<HeldReservation>,
    ) -> Self {
        let id = from_ref(socket.as_ref()).addr();
        sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, Arc::new(Session { socket, held }));
        Self {
            sessions,
            id,
            _slot: slot,
        }
    }
}

#[async_trait]
impl WebSocketRelayPort for SocketPorts {
    async fn relay(&self, args: &WebSocketArgs, client: &dyn ClientSocket, auth: &UserAPIKeyAuth) {
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&from_ref(client).addr())
            .cloned();
        let Some(active) = session else {
            tracing::error!("the upgraded pass-through socket is unavailable");
            return;
        };
        let RequestRoutes { server, parts } = self.routes.as_ref();
        let Ok(runtime) = shared_runtime(server) else {
            tracing::error!("the pass-through socket runtime is unavailable");
            return;
        };
        let proxy = Arc::clone(&server.shared.http.policy);
        let relay = WebSocketRelay::new(WebSocketDeps {
            hooks: Arc::clone(&parts.hooks),
            logs: Arc::clone(&parts.logs),
            worker: Arc::clone(&runtime.streaming.queue),
            completion: Arc::clone(&runtime.completion),
            binder: runtime.binder(active.held.as_ref().and_then(|held| held.handle.clone())),
            connector: Arc::new(TungsteniteConnector { proxy }),
            redactor: Arc::clone(&parts.redactor),
        });
        let input = RelayArgs {
            target: args.target.clone(),
            custom_headers: args.custom_headers.clone(),
            forward_headers: args.forward_headers,
            endpoint: args.endpoint.clone(),
            cost_per_request: args.cost_per_request,
            accept_websocket: args.accept_websocket,
            setup_model_rewriter: args.setup_model_rewriter.clone(),
        };
        if let Err(error) = Box::pin(relay.relay(&input, active.socket.as_ref(), auth)).await {
            tracing::error!(%error, "the pass-through WebSocket relay failed");
        }
    }
}
