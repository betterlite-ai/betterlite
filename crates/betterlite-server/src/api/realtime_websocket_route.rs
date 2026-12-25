mod accepted;
mod client;
mod tests;

use std::convert::Infallible;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::realtime_backend_transport::protocol::{ClientHandle, ClientSlot};
use betterlite_core::api::realtime_contracts::transport::WebSocketScope;
use betterlite_core::api::realtime_websocket_route::session_end::SessionLogged;
use betterlite_core::api::realtime_websocket_route::{
    QueryTemplates, RealtimeQuery, RejectError, Rejection, SessionReleases, reject_session,
    selected_subprotocol,
};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    RouteSocket, SocketAuth, SocketRoute, SocketServePort,
};
use indexmap::IndexMap;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use self::accepted::accepted_session;
use self::client::RouteClient;
use crate::admin_settings_views::denial::log_model_access_denial;
use crate::auth::auth_route_patterns::empty_forbidden;
use crate::pre_call::step_port::PreCall;

// can_key_call_resolved_model over the rule the auth stage installed for this handshake
#[async_trait]
pub trait RealtimeAccess: Send + Sync {
    async fn authorize(
        &self,
        request: &Parts,
        key: &UserAPIKeyAuth,
        model: &str,
    ) -> Result<(), Box<ProxyException>>;
}

// release_or_invalidate_budget_reservation and the v3 limiter's disconnect release, which log their own failures
#[async_trait]
pub trait RealtimeReleases: Send + Sync {
    async fn release_budget(&self, reservation: &ReservationHandle);

    async fn release_parallel(&self, key: &UserAPIKeyAuth, call_id: Option<&str>);
}

// what route_request and the awaited session get once the pre-call answered
pub struct SessionCall {
    pub model: String,
    pub query_params: IndexMap<String, String>,
    pub data: JsonMap,
    pub logging: LoggingState,
    pub key: UserAPIKeyAuth,
    pub client: ClientHandle,
    pub cancellation: CancellationToken,
}

// the endpoint's two except branches: a refused upstream handshake, and the text of every other failure
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionFailure {
    HandshakeRefused { status_code: u16 },
    Internal { message: String },
}

// the logging object's two keys, which finally reads after either branch, and the failure the session ended on
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionEnd {
    pub logged: SessionLogged,
    pub failure: Option<SessionFailure>,
}

#[async_trait]
pub trait RealtimeSessions: Send + Sync {
    async fn run(&self, call: SessionCall) -> SessionEnd;
}

pub struct RealtimeRouteDeps {
    pub sockets: Arc<dyn SocketServePort>,
    pub access: Arc<dyn RealtimeAccess>,
    pub pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub sessions: Arc<dyn RealtimeSessions>,
    pub releases: Arc<dyn RealtimeReleases>,
    pub redactor: Arc<Redactor>,
    pub templates: QueryTemplates,
    // a cancelled token is the pre-call's CancelledError, which frees only the parallel slot
    pub cancellation: CancellationToken,
}

// what the handshake request hands the route before axum takes the request for the upgrade
struct Handshake {
    query: RealtimeQuery,
    scope: WebSocketScope,
    request: Parts,
    reservation: Option<ReservationSlot<ReservationHandle>>,
}

// the releases for the key the handshake authenticated; the call id names the slot the pre-call stashed
struct KeyReleases<'session> {
    ports: &'session dyn RealtimeReleases,
    key: &'session UserAPIKeyAuth,
    reservation: Option<ReservationHandle>,
    call_id: Option<String>,
}

#[async_trait]
impl SessionReleases for KeyReleases<'_> {
    type Error = Infallible;

    async fn release_budget(&self) -> Result<(), Infallible> {
        if let Some(reservation) = &self.reservation {
            self.ports.release_budget(reservation).await;
        }
        Ok(())
    }

    async fn release_parallel(&self) -> Result<(), Infallible> {
        self.ports
            .release_parallel(self.key, self.call_id.as_deref())
            .await;
        Ok(())
    }
}

// the endpoint's three decorators, registered once each over the same handler
pub fn realtime_websocket_router(deps: RealtimeRouteDeps) -> Router {
    Router::new()
        .route("/openai/v1/realtime", get(entry))
        .route("/v1/realtime", get(entry))
        .route("/realtime", get(entry))
        .with_state(Arc::new(deps))
}

// the key layer authenticated the handshake already, so a request without its key never passed the auth stage
async fn entry(State(deps): State<Arc<RealtimeRouteDeps>>, request: Request) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return empty_forbidden();
    };
    let handshake = Handshake {
        query: RealtimeQuery::parse(request.uri().query().unwrap_or_default()),
        scope: asgi_scope(request.headers()),
        request: synthetic_request(&request),
        reservation: request
            .extensions()
            .get::<ReservationSlot<ReservationHandle>>()
            .cloned(),
    };
    let sockets = Arc::clone(&deps.sockets);
    let route: SocketRoute = Box::new(move |socket, served_key| {
        Box::pin(
            async move { Box::pin(realtime_session(&deps, &handshake, &socket, served_key)).await },
        )
    });
    sockets
        .serve(request, SocketAuth::Key(Box::new(key)), route)
        .await
}

// the session's releases and client handle, built once whichever branch the handshake takes
async fn realtime_session(
    deps: &RealtimeRouteDeps,
    handshake: &Handshake,
    socket: &Arc<dyn RouteSocket>,
    served_key: Option<UserAPIKeyAuth>,
) -> Response {
    let Some(key) = served_key else {
        return Response::new(Body::empty());
    };
    // LiteLLM's release middleware waits for the socket to end, so the route keeps the reservation past the 101
    let reservation = handshake
        .reservation
        .as_ref()
        .and_then(|slot| slot.0.lock().unwrap_or_else(PoisonError::into_inner).take());
    let mut releases = KeyReleases {
        ports: deps.releases.as_ref(),
        key: &key,
        reservation,
        call_id: None,
    };
    let mut client = ClientSlot {
        handle: ClientHandle {
            socket: Arc::new(Mutex::new(Box::new(RouteClient {
                socket: Arc::clone(socket),
            }))),
            scope: handshake.scope.clone(),
        },
    };
    let Some(model) = admitted(deps, handshake, &mut client, &releases).await else {
        return Response::new(Body::empty());
    };
    let protocol = selected_subprotocol(&handshake.scope);
    if let Err(error) = socket.accept_with_protocol(protocol).await {
        tracing::warn!(%error, "the realtime client was not accepted");
        let Ok(()) = releases.release_budget().await;
        return Response::new(Body::empty());
    }
    Box::pin(accepted_session(
        deps,
        handshake,
        model,
        &mut client,
        &mut releases,
    ))
    .await;
    Response::new(Body::empty())
}

// a missing or denied model closes before accept, which uvicorn answers with a bare 403
async fn admitted(
    deps: &RealtimeRouteDeps,
    handshake: &Handshake,
    client: &mut ClientSlot,
    releases: &KeyReleases<'_>,
) -> Option<String> {
    let Some(model) = handshake.query.route_model().map(str::to_owned) else {
        rejected(reject_session(client, releases, Rejection::ModelMissing).await);
        return None;
    };
    let authorized = deps
        .access
        .authorize(&handshake.request, releases.key, &model)
        .await;
    let Err(denial) = authorized else {
        return Some(model);
    };
    log_model_access_denial(&*denial);
    let rejection = Rejection::ModelDenied {
        message: &denial.message,
    };
    rejected(reject_session(client, releases, rejection).await);
    None
}

// the close a rejection attempts fails on a client that is already gone, and both releases ran either way
fn rejected(result: Result<(), RejectError<Infallible>>) {
    if let Err(error) = result {
        tracing::debug!(%error, "the rejected realtime session did not close");
    }
}

// ASGI's raw headers: lowercase names, each value decoded as latin-1 the way Starlette reads it
fn asgi_scope(headers: &HeaderMap) -> WebSocketScope {
    let pairs = headers.iter().map(|(name, value)| {
        let text: String = value
            .as_bytes()
            .iter()
            .map(|byte| char::from(*byte))
            .collect();
        (name.as_str().to_owned(), text)
    });
    WebSocketScope {
        headers: pairs.collect(),
    }
}

// REALTIME_REQUEST_SCOPE_TEMPLATE's POST request, carrying the handshake's headers and its original URL
fn synthetic_request(request: &Request) -> Parts {
    let (mut parts, _body) = Request::new(Body::empty()).into_parts();
    parts.method = Method::POST;
    parts.uri = request.uri().clone();
    parts.headers = request.headers().clone();
    parts.extensions = request.extensions().clone();
    parts
}
