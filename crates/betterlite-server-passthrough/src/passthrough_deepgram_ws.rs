use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::deepgram::listen_metadata::error::ListenMetadataError;
use betterlite_core::api::deepgram::listen_metadata::pricing::{
    PROVIDER, is_priced, pricing_model,
};
use betterlite_core::api::deepgram::listen_metadata::query::{ListenQuery, decode_listen_query};
use betterlite_core::api::deepgram::listen_metadata::target::{
    ListenTarget, parse_listen_target, websocket_target,
};
use betterlite_models::catalog::ModelCatalog;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::passthrough_openai_routes::negotiated_subprotocol;
use crate::passthrough_openai_routes::socket::{
    RouteSocket, SocketAuth, SocketRoute, SocketServePort, WebSocketArgs, WebSocketRelayPort,
};

const MISSING_KEY: &str =
    "Required 'DEEPGRAM_API_KEY' in environment to make pass-through calls to Deepgram.";
const INVALID_TARGET: &str = "the Deepgram listen target could not be built";

pub enum ModelAuth {
    Key(Box<UserAPIKeyAuth>),
    Closed,
}

#[async_trait]
pub trait ModelSocketAuth: Send + Sync {
    async fn authenticate(&self, socket: &dyn RouteSocket, model: &str) -> ModelAuth;
}

pub struct DeepgramDeps {
    pub sockets: Arc<dyn SocketServePort>,
    pub auth: Arc<dyn ModelSocketAuth>,
    pub relay: Arc<dyn WebSocketRelayPort>,
    pub credentials: Arc<PassthroughEndpointRouter>,
    pub catalog: Arc<ModelCatalog>,
}

pub fn deepgram_router(deps: Arc<DeepgramDeps>) -> Router {
    Router::new()
        .route("/deepgram/listen", get(listen))
        .route("/deepgram/v1/listen", get(listen))
        .with_state(deps)
}

async fn listen(State(deps): State<Arc<DeepgramDeps>>, request: Request) -> Response {
    let sockets = Arc::clone(&deps.sockets);
    let route: SocketRoute = Box::new(move |socket, _key| {
        Box::pin(async move { deepgram_listen_route(socket, &deps).await })
    });
    sockets.serve(request, SocketAuth::Route, route).await
}

pub async fn deepgram_listen_route(socket: Arc<dyn RouteSocket>, deps: &DeepgramDeps) -> Response {
    let query = decode_listen_query(socket.query().as_bytes());
    let key = match deps
        .auth
        .authenticate(socket.as_ref(), query.requested_model())
        .await
    {
        ModelAuth::Key(key) => *key,
        ModelAuth::Closed => return Response::new(Body::empty()),
    };
    let Some(api_key) = deps.credentials.get_credentials("deepgram", None) else {
        close_socket(socket.as_ref(), 1011, MISSING_KEY).await;
        return Response::new(Body::empty());
    };
    accept_with_subprotocol(socket.as_ref()).await;
    let callbacks = query.callback_params();
    if !callbacks.is_empty() {
        let reason = format!(
            "Deepgram callback delivery is not supported through the proxy: remove {}",
            callbacks.join(", ")
        );
        close_socket(socket.as_ref(), 1008, &reason).await;
        return Response::new(Body::empty());
    }
    let api_base = deps
        .credentials
        .environment
        .lookup("DEEPGRAM_API_BASE")
        .filter(|value| !value.is_empty());
    let (target, parsed) = match listen_target(api_base.as_deref(), &query) {
        Ok(target) => target,
        Err(error) => {
            tracing::warn!(%error, "the Deepgram listen target could not be built");
            close_socket(socket.as_ref(), 1011, INVALID_TARGET).await;
            return Response::new(Body::empty());
        }
    };
    if !is_priced(deps.catalog.as_ref(), &parsed) {
        let reason = format!(
            "No streaming price for '{PROVIDER}/{}': add it to the model cost map to enable it",
            pricing_model(&parsed)
        );
        close_socket(socket.as_ref(), 1008, &reason).await;
        return Response::new(Body::empty());
    }
    let mut custom_headers = IndexMap::new();
    custom_headers.insert(
        "Authorization".to_owned(),
        format!("Token {}", api_key.expose_secret()),
    );
    let args = WebSocketArgs {
        target,
        custom_headers,
        forward_headers: false,
        endpoint: Some(socket.path().to_owned()),
        cost_per_request: None,
        accept_websocket: false,
    };
    deps.relay.relay(&args, socket.as_ref(), &key).await;
    Response::new(Body::empty())
}

fn listen_target(
    api_base: Option<&str>,
    query: &ListenQuery,
) -> Result<(String, ListenTarget), ListenMetadataError> {
    let target = websocket_target(api_base, query)?;
    let parsed = parse_listen_target(&target)?;
    Ok((target, parsed))
}

async fn accept_with_subprotocol(socket: &dyn RouteSocket) {
    let subprotocol = negotiated_subprotocol(socket);
    if let Err(error) = socket.accept_with_protocol(subprotocol.as_deref()).await {
        tracing::warn!(%error.message, "the Deepgram websocket could not be accepted");
    }
}

async fn close_socket(socket: &dyn RouteSocket, code: u16, reason: &str) {
    if let Err(error) = socket.close(code, reason).await {
        tracing::warn!(%error.message, "the Deepgram websocket could not be closed");
    }
}

#[cfg(test)]
mod tests;
