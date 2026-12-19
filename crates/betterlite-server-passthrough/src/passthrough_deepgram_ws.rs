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
use secrecy::{ExposeSecret, SecretString};

use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::passthrough_openai_routes::negotiated_subprotocol;
use crate::passthrough_openai_routes::socket::{
    RouteSocket, SocketAuth, SocketRoute, SocketServePort, WebSocketRelayPort,
    relay_authorized_socket,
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
    let Some(key) = authenticate_socket(socket.as_ref(), deps, &query).await else {
        return Response::new(Body::empty());
    };
    let Some(api_key) = deepgram_api_key(socket.as_ref(), deps).await else {
        return Response::new(Body::empty());
    };
    let Some(target) = deepgram_target(socket.as_ref(), deps, &query).await else {
        return Response::new(Body::empty());
    };
    let relay = deps.relay.as_ref();
    let authorization = format!("Token {}", api_key.expose_secret());
    relay_authorized_socket(socket.as_ref(), &key, relay, authorization, target).await;
    Response::new(Body::empty())
}

async fn authenticate_socket(
    socket: &dyn RouteSocket,
    deps: &DeepgramDeps,
    query: &ListenQuery,
) -> Option<UserAPIKeyAuth> {
    match deps
        .auth
        .authenticate(socket, query.requested_model())
        .await
    {
        ModelAuth::Key(key) => Some(*key),
        ModelAuth::Closed => None,
    }
}

async fn deepgram_api_key(socket: &dyn RouteSocket, deps: &DeepgramDeps) -> Option<SecretString> {
    match deps.credentials.get_credentials("deepgram", None).await {
        Ok(Some(api_key)) => Some(api_key),
        Ok(None) => {
            close_socket(socket, 1011, MISSING_KEY).await;
            None
        }
        Err(error) => {
            let failure = error.to_string();
            close_socket(socket, 1011, &failure).await;
            None
        }
    }
}

async fn deepgram_target(
    socket: &dyn RouteSocket,
    deps: &DeepgramDeps,
    query: &ListenQuery,
) -> Option<String> {
    accept_with_subprotocol(socket).await;
    if let Some(reason) = query_rejection(query) {
        close_socket(socket, 1008, &reason).await;
        return None;
    }
    let api_base = match deps
        .credentials
        .secrets
        .secret_str("DEEPGRAM_API_BASE")
        .await
    {
        Ok(api_base) => api_base,
        Err(error) => {
            let failure = error.to_string();
            close_socket(socket, 1011, &failure).await;
            return None;
        }
    };
    let base_text = api_base.as_ref().map(ExposeSecret::expose_secret);
    let (target, parsed) = match listen_target(base_text, query) {
        Ok(target) => target,
        Err(error) => {
            tracing::warn!(%error, "the Deepgram listen target could not be built");
            close_socket(socket, 1011, INVALID_TARGET).await;
            return None;
        }
    };
    if let Some(reason) = pricing_rejection(deps.catalog.as_ref(), &parsed) {
        close_socket(socket, 1008, &reason).await;
        return None;
    }
    Some(target)
}

fn query_rejection(query: &ListenQuery) -> Option<String> {
    let callbacks = query.callback_params();
    if callbacks.is_empty() {
        return None;
    }
    Some(format!(
        "Deepgram callback delivery is not supported through the proxy: remove {}",
        callbacks.join(", ")
    ))
}

fn pricing_rejection(catalog: &ModelCatalog, parsed: &ListenTarget) -> Option<String> {
    if is_priced(catalog, parsed) {
        return None;
    }
    Some(format!(
        "No streaming price for '{PROVIDER}/{}': add it to the model cost map to enable it",
        pricing_model(parsed)
    ))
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

mod tests;
