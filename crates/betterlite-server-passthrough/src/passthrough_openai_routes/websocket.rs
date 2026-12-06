use std::sync::Arc;

use axum::body::Body;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::passthrough_websocket::Settings;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde::Serialize;

use super::helpers::{INVALID_BASE_URL, MISSING_OPENAI_KEY, openai_base_target_url};
use super::socket::{ModelAllowlistPort, RouteSocket, WebSocketArgs, WebSocketRelayPort};
use super::{negotiated_subprotocol, openai_websocket_target, openai_ws_refusal};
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
    let Some(key) = key else {
        close_socket(socket.as_ref(), 1011, MISSING_OPENAI_KEY).await;
        return Response::new(Body::empty());
    };
    if let Some(refusal) = openai_ws_refusal(deps.settings, &key, deps.allowlists).await {
        if let Err(error) = socket.accept_with_protocol(subprotocol.as_deref()).await {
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
        close_socket(socket.as_ref(), 1008, refusal.close_reason).await;
        return Response::new(Body::empty());
    }
    let base_url = openai_base_target_url(deps.credentials);
    let Some(api_key) = deps.credentials.get_credentials("openai", None) else {
        close_socket(socket.as_ref(), 1011, MISSING_OPENAI_KEY).await;
        return Response::new(Body::empty());
    };
    let target = match openai_websocket_target(&base_url, endpoint, socket.query()) {
        Ok(target) => target,
        Err(error) => {
            tracing::warn!(%error, "the OpenAI websocket target could not be built");
            close_socket(socket.as_ref(), 1011, INVALID_BASE_URL).await;
            return Response::new(Body::empty());
        }
    };
    if let Err(error) = socket.accept_with_protocol(subprotocol.as_deref()).await {
        tracing::warn!(%error.message, "the OpenAI websocket could not be accepted");
        return Response::new(Body::empty());
    }
    let mut custom_headers = IndexMap::new();
    custom_headers.insert(
        "Authorization".to_owned(),
        format!("Bearer {}", api_key.expose_secret()),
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

async fn close_socket(socket: &dyn RouteSocket, code: u16, reason: &str) {
    if let Err(error) = socket.close(code, reason).await {
        tracing::warn!(%error.message, "the websocket could not be closed");
    }
}
