use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};

use super::ports::{PassThroughRoutePort, RouteCall, RouteParams};
use super::socket::{
    ClientFrame, ClientSocket, ModelAllowlistPort, RouteSocket, SocketAuth, SocketError,
    SocketRoute, SocketServePort, WebSocketArgs, WebSocketRelayPort,
};
use crate::pass_through_credentials::PassthroughEndpointRouter;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SocketEvent {
    Accepted(Option<String>),
    Text(String),
    SentBytes(Vec<u8>),
    Closed { code: u16, reason: String },
}

pub struct ScriptedSocket {
    events: Mutex<Vec<SocketEvent>>,
    headers: HeaderMap,
    path: String,
    query: String,
}

impl ScriptedSocket {
    #[must_use]
    pub fn new(path: &str, query: &str, subprotocols: Option<&str>) -> Self {
        let mut headers = HeaderMap::new();
        if let Some(value) =
            subprotocols.and_then(|text| HeaderValue::from_bytes(text.as_bytes()).ok())
        {
            headers.insert("sec-websocket-protocol", value);
        }
        Self {
            events: Mutex::new(Vec::new()),
            headers,
            path: path.to_owned(),
            query: query.to_owned(),
        }
    }

    #[must_use]
    pub fn events(&self) -> Vec<SocketEvent> {
        lock(&self.events).clone()
    }
}

#[async_trait]
impl ClientSocket for ScriptedSocket {
    async fn accept(&self) -> Result<(), SocketError> {
        lock(&self.events).push(SocketEvent::Accepted(None));
        Ok(())
    }

    async fn receive(&self) -> Result<ClientFrame, SocketError> {
        Ok(ClientFrame::Disconnect)
    }

    async fn send_text(&self, text: &str) -> Result<(), SocketError> {
        lock(&self.events).push(SocketEvent::Text(text.to_owned()));
        Ok(())
    }

    async fn send_bytes(&self, bytes: Bytes) -> Result<(), SocketError> {
        lock(&self.events).push(SocketEvent::SentBytes(bytes.to_vec()));
        Ok(())
    }

    async fn close(&self, code: u16, reason: &str) -> Result<(), SocketError> {
        lock(&self.events).push(SocketEvent::Closed {
            code,
            reason: reason.to_owned(),
        });
        Ok(())
    }

    fn headers(&self) -> HeaderMap {
        self.headers.clone()
    }
}

#[async_trait]
impl RouteSocket for ScriptedSocket {
    async fn accept_with_protocol(&self, subprotocol: Option<&str>) -> Result<(), SocketError> {
        lock(&self.events).push(SocketEvent::Accepted(subprotocol.map(str::to_owned)));
        Ok(())
    }

    fn path(&self) -> &str {
        &self.path
    }

    fn query(&self) -> &str {
        &self.query
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServedRequest {
    pub uri: String,
    pub authenticated: bool,
}

pub struct RecordingServe {
    socket: Arc<ScriptedSocket>,
    seen: Mutex<Vec<ServedRequest>>,
}

impl RecordingServe {
    #[must_use]
    pub fn new(socket: Arc<ScriptedSocket>) -> Self {
        Self {
            socket,
            seen: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn seen(&self) -> Vec<ServedRequest> {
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

pub struct StaticAllowlists {
    lists: Vec<Vec<String>>,
    calls: Mutex<usize>,
}

impl StaticAllowlists {
    #[must_use]
    pub fn new(lists: Vec<Vec<String>>) -> Self {
        Self {
            lists,
            calls: Mutex::new(0),
        }
    }

    #[must_use]
    pub fn calls(&self) -> usize {
        *lock(&self.calls)
    }
}

#[async_trait]
impl ModelAllowlistPort for StaticAllowlists {
    async fn model_allowlists(&self, _auth: &UserAPIKeyAuth) -> Vec<Vec<String>> {
        *lock(&self.calls) += 1;
        self.lists.clone()
    }
}

pub struct RecordingRelay {
    calls: Mutex<Vec<WebSocketArgs>>,
}

impl RecordingRelay {
    #[must_use]
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn calls(&self) -> Vec<WebSocketArgs> {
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
pub struct RecordedRoute {
    pub endpoint: String,
    pub target: String,
    pub streaming: bool,
    pub provider: Option<String>,
    pub authorization: Option<String>,
    pub request_uri: String,
}

pub struct RecordingRouteHandler {
    routes: Mutex<Vec<RecordedRoute>>,
}

impl RecordingRouteHandler {
    #[must_use]
    pub fn new() -> Self {
        Self {
            routes: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn routes(&self) -> Vec<RecordedRoute> {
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
pub fn credentials(environment: &[(&str, &str)]) -> PassthroughEndpointRouter {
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

pub fn user_key() -> Result<UserAPIKeyAuth, AuthError> {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
}
