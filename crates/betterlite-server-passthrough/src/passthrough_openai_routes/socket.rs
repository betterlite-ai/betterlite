use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::model_grant_intersection::error::IntersectionError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::passthrough::websocket::{SetupModelRewriter, WebSocketState};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct SocketError {
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientFrame {
    Text(String),
    Binary(Bytes),
    Disconnect,
}

#[async_trait]
pub trait ClientSocket: Send + Sync {
    async fn accept(&self) -> Result<(), SocketError>;
    async fn receive(&self) -> Result<ClientFrame, SocketError>;
    async fn send_text(&self, text: &str) -> Result<(), SocketError>;
    async fn send_bytes(&self, bytes: Bytes) -> Result<(), SocketError>;
    async fn close(&self, code: u16, reason: &str) -> Result<(), SocketError>;
    fn headers(&self) -> HeaderMap;
    fn client_state(&self) -> WebSocketState;
}

#[async_trait]
pub trait RouteSocket: ClientSocket {
    async fn accept_with_protocol(&self, subprotocol: Option<&str>) -> Result<(), SocketError>;
    fn path(&self) -> &str;
    fn query(&self) -> &str;
}

// no Debug or equality: the Vertex Live rewrite is a function
#[derive(Clone)]
pub struct WebSocketArgs {
    pub target: String,
    pub custom_headers: IndexMap<String, String>,
    pub forward_headers: bool,
    pub endpoint: Option<String>,
    pub cost_per_request: Option<Decimal>,
    pub accept_websocket: bool,
    pub setup_model_rewriter: Option<Arc<SetupModelRewriter>>,
}

pub enum SocketAuth {
    Key(Box<UserAPIKeyAuth>),
    Route,
}

pub type SocketFuture = Pin<Box<dyn Future<Output = Response> + Send>>;

pub type SocketRoute =
    Box<dyn FnOnce(Arc<dyn RouteSocket>, Option<UserAPIKeyAuth>) -> SocketFuture + Send>;

#[async_trait]
pub trait SocketServePort: Send + Sync {
    async fn serve(&self, request: Request, auth: SocketAuth, route: SocketRoute) -> Response;
}

#[async_trait]
pub trait WebSocketRelayPort: Send + Sync {
    async fn relay(&self, args: &WebSocketArgs, client: &dyn ClientSocket, auth: &UserAPIKeyAuth);
}

pub async fn relay_authorized_socket(
    socket: &dyn RouteSocket,
    key: &UserAPIKeyAuth,
    relay: &dyn WebSocketRelayPort,
    authorization: String,
    target: String,
) {
    let mut custom_headers = IndexMap::new();
    custom_headers.insert("Authorization".to_owned(), authorization);
    let args = WebSocketArgs {
        target,
        custom_headers,
        forward_headers: false,
        endpoint: Some(socket.path().to_owned()),
        cost_per_request: None,
        accept_websocket: false,
        setup_model_rewriter: None,
    };
    relay.relay(&args, socket, key).await;
}

// enforced_model_allowlists raises on a failed read, so the socket fails closed instead of reading an empty answer
#[derive(Debug, thiserror::Error)]
pub enum AllowlistError {
    #[error(transparent)]
    Intersection(#[from] IntersectionError),
    #[error("the model grant sources could not be built")]
    SourcesUnavailable,
}

#[async_trait]
pub trait ModelAllowlistPort: Send + Sync {
    async fn model_allowlists(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<Vec<String>>, AllowlistError>;
}
