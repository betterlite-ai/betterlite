use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};

use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::passthrough_openai_routes::ports::{PassThroughRoutePort, RouteCall, RouteParams};
use crate::passthrough_openai_routes::socket::{
    ClientSocket, RouteSocket, SocketAuth, SocketRoute, SocketServePort, WebSocketArgs,
    WebSocketRelayPort,
};
use crate::passthrough_openai_routes::testing::{ScriptedSocket, SocketEvent};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServedRequest {
    pub(crate) uri: String,
    pub(crate) authenticated: bool,
}

pub(crate) struct RecordingServe {
    socket: Arc<ScriptedSocket>,
    seen: Mutex<Vec<ServedRequest>>,
}

impl RecordingServe {
    #[must_use]
    pub(crate) fn new(socket: Arc<ScriptedSocket>) -> Self {
        Self {
            socket,
            seen: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub(crate) fn seen(&self) -> Vec<ServedRequest> {
        lock(&self.seen).clone()
    }
}

#[async_trait]
impl SocketServePort for RecordingServe {
    async fn serve(&self, request: Request, auth: SocketAuth, route: SocketRoute) -> Response {
        let (authenticated, key) = match auth {
            SocketAuth::Key(key) => (true, Some(key)),
            SocketAuth::Route => (false, None),
        };
        lock(&self.seen).push(ServedRequest {
            uri: request.uri().to_string(),
            authenticated,
        });
        let socket: Arc<dyn RouteSocket> = self.socket.clone();
        route(socket, key).await
    }
}

pub(crate) struct RecordingRelay {
    calls: Mutex<Vec<WebSocketArgs>>,
}

impl RecordingRelay {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub(crate) fn calls(&self) -> Vec<WebSocketArgs> {
        lock(&self.calls).clone()
    }
}

impl Default for RecordingRelay {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl WebSocketRelayPort for RecordingRelay {
    async fn relay(
        &self,
        args: &WebSocketArgs,
        _client: &dyn ClientSocket,
        _auth: &UserAPIKeyAuth,
    ) {
        lock(&self.calls).push(args.clone());
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecordedRoute {
    pub(crate) endpoint: String,
    pub(crate) target: String,
    pub(crate) streaming: bool,
    pub(crate) provider: Option<String>,
    pub(crate) authorization: Option<String>,
    pub(crate) request_uri: String,
}

pub(crate) struct RecordingRouteHandler {
    routes: Mutex<Vec<RecordedRoute>>,
}

impl RecordingRouteHandler {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            routes: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub(crate) fn routes(&self) -> Vec<RecordedRoute> {
        lock(&self.routes).clone()
    }
}

impl Default for RecordingRouteHandler {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl PassThroughRoutePort for RecordingRouteHandler {
    async fn call_route(&self, params: RouteParams, call: RouteCall<'_>) -> Response {
        let authorization = params
            .custom_headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        lock(&self.routes).push(RecordedRoute {
            endpoint: params.endpoint,
            target: params.target,
            streaming: params.is_streaming_request,
            provider: params.custom_llm_provider,
            authorization,
            request_uri: call.request.uri().to_string(),
        });
        (StatusCode::CREATED, "relayed").into_response()
    }
}

#[must_use]
pub(crate) fn credentials(environment: &[(&str, &str)]) -> PassthroughEndpointRouter {
    let environment: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    PassthroughEndpointRouter {
        deployments: Vec::new(),
        resolve_provider: Arc::new(|_model: &str, _provider: Option<&str>| None),
        credentials: CredentialSnapshot::default(),
        environment: Arc::new(environment),
        vertex_by_deployment_key: BTreeMap::new(),
        default_vertex_config: None,
    }
}

pub(crate) fn user_key() -> Result<UserAPIKeyAuth, AuthError> {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
}

#[tokio::test]
async fn scripted_socket_records_accept_and_sent_bytes() {
    let socket = ScriptedSocket::new("/openai/v1/realtime", "", None);
    socket.accept().await.expect("the scripted socket accepts");
    socket
        .send_bytes(Bytes::from_static(b"frame"))
        .await
        .expect("the scripted socket sends bytes");
    assert_eq!(
        socket.events(),
        vec![
            SocketEvent::Accepted(None),
            SocketEvent::SentBytes(b"frame".to_vec()),
        ]
    );
}
