use std::sync::Arc;

use axum::body::Body;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::passthrough_websocket::Settings;
use secrecy::ExposeSecret as _;
use serde::Serialize;

use super::helpers::{
    ALLOWLISTS_UNREAD, INVALID_BASE_URL, MISSING_OPENAI_KEY, openai_base_target_url,
};
use super::socket::{
    ClientSocket, ModelAllowlistPort, RouteSocket, WebSocketRelayPort, relay_authorized_socket,
};
use super::{OpenAiWsRefusal, negotiated_subprotocol, openai_websocket_target, openai_ws_refusal};
use crate::pass_through_credentials::PassthroughEndpointRouter;

pub struct OpenAiWebSocketDeps<'deps> {
    pub relay: &'deps dyn WebSocketRelayPort,
    pub credentials: &'deps PassthroughEndpointRouter,
    pub settings: &'deps Settings,
    pub allowlists: &'deps dyn ModelAllowlistPort,
}

#[derive(Serialize)]
struct ErrorFrame<'frame> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    error: ErrorPayload<'frame>,
}

#[derive(Serialize)]
struct ErrorPayload<'frame> {
    #[serde(rename = "type")]
    error_type: &'static str,
    message: &'frame str,
}

pub async fn openai_websocket_route(
    socket: Arc<dyn RouteSocket>,
    key: Option<UserAPIKeyAuth>,
    endpoint: &str,
    deps: OpenAiWebSocketDeps<'_>,
) -> Response {
    let subprotocol = negotiated_subprotocol(socket.as_ref());
    let Some(auth) = key else {
        close_socket(&*socket, 1011, MISSING_OPENAI_KEY).await;
        return Response::new(Body::empty());
    };
    if let Some(answer) = refused(socket.as_ref(), subprotocol.as_deref(), &auth, &deps).await {
        return answer;
    }
    let environment = deps.credentials.secrets.environment.lock().await.clone();
    let base_url = openai_base_target_url(&environment);
    let api_key = match deps.credentials.get_credentials("openai", None).await {
        Ok(Some(api_key)) => api_key,
        Ok(None) => {
            close_socket(&*socket, 1011, MISSING_OPENAI_KEY).await;
            return Response::new(Body::empty());
        }
        Err(error) => {
            let failure = error.to_string();
            close_socket(&*socket, 1011, &failure).await;
            return Response::new(Body::empty());
        }
    };
    let target = match openai_websocket_target(&base_url, endpoint, socket.query()) {
        Ok(target) => target,
        Err(error) => {
            tracing::warn!(%error, "the OpenAI websocket target could not be built");
            close_socket(&*socket, 1011, INVALID_BASE_URL).await;
            return Response::new(Body::empty());
        }
    };
    if let Err(error) = socket.accept_with_protocol(subprotocol.as_deref()).await {
        tracing::warn!(%error.message, "the OpenAI websocket could not be accepted");
        return Response::new(Body::empty());
    }
    let authorization = format!("Bearer {}", api_key.expose_secret());
    relay_authorized_socket(socket.as_ref(), &auth, deps.relay, authorization, target).await;
    Response::new(Body::empty())
}

// a refusal is answered on the socket, and a failed allowlist read closes it as the error LiteLLM raises there would
async fn refused(
    socket: &dyn RouteSocket,
    subprotocol: Option<&str>,
    auth: &UserAPIKeyAuth,
    deps: &OpenAiWebSocketDeps<'_>,
) -> Option<Response> {
    match openai_ws_refusal(deps.settings, auth, deps.allowlists).await {
        Ok(Some(refusal)) => Some(refuse_openai_socket(socket, subprotocol, refusal).await),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(%error, "the model allowlists of the key could not be read");
            close_socket(socket, 1011, ALLOWLISTS_UNREAD).await;
            Some(Response::new(Body::empty()))
        }
    }
}

async fn refuse_openai_socket(
    socket: &dyn RouteSocket,
    subprotocol: Option<&str>,
    refusal: OpenAiWsRefusal,
) -> Response {
    if let Err(error) = socket.accept_with_protocol(subprotocol).await {
        tracing::warn!(%error.message, "the OpenAI websocket could not be accepted");
        return Response::new(Body::empty());
    }
    let frame = ErrorFrame {
        frame_type: "error",
        error: ErrorPayload {
            error_type: "invalid_request_error",
            message: refusal.message,
        },
    };
    match serde_json::to_string(&frame) {
        Ok(text) => {
            if let Err(error) = socket.send_text(&text).await {
                tracing::warn!(%error.message, "the refusal frame could not be sent");
            }
        }
        Err(error) => tracing::warn!(%error, "the refusal frame could not be serialized"),
    }
    close_socket(socket, 1008, refusal.close_reason).await;
    Response::new(Body::empty())
}

pub(crate) async fn close_socket(socket: &dyn ClientSocket, code: u16, reason: &str) {
    if let Err(error) = socket.close(code, reason).await {
        tracing::warn!(%error.message, "the websocket could not be closed");
    }
}
