use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::passthrough_websocket::Settings;
use serde::Deserialize;

use super::testing::{RecordingRelay, UnreadableAllowlists, credentials, user_key};
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::passthrough_openai_routes::helpers::{
    ALLOWLISTS_UNREAD, INVALID_BASE_URL, MISSING_OPENAI_KEY,
};
use crate::passthrough_openai_routes::testing::{ScriptedSocket, SocketEvent, StaticAllowlists};
use crate::passthrough_openai_routes::websocket::{OpenAiWebSocketDeps, openai_websocket_route};
use crate::passthrough_openai_routes::{
    DISABLED_WS_CLOSE_REASON, DISABLED_WS_MESSAGE, RESTRICTED_WS_CLOSE_REASON,
    RESTRICTED_WS_MESSAGE,
};

#[derive(Deserialize)]
struct Frame {
    #[serde(rename = "type")]
    kind: String,
    error: FrameError,
}

#[derive(Deserialize)]
struct FrameError {
    #[serde(rename = "type")]
    kind: String,
    message: String,
}

fn settings(enabled: bool) -> Settings {
    Settings {
        enable_websocket_passthrough: enabled,
    }
}

fn frame(events: &[SocketEvent]) -> Frame {
    let SocketEvent::Text(text) = &events[1] else {
        panic!("the second socket event is the error frame");
    };
    serde_json::from_str(text).expect("the refusal frame parses")
}

fn assert_refusal(events: &[SocketEvent], accepted: Option<&str>, message: &str, reason: &str) {
    assert_eq!(events.len(), 3);
    assert_eq!(
        events[0],
        SocketEvent::Accepted(accepted.map(str::to_owned))
    );
    let parsed = frame(events);
    assert_eq!(parsed.kind, "error");
    assert_eq!(parsed.error.kind, "invalid_request_error");
    assert_eq!(parsed.error.message, message);
    assert_eq!(
        events[2],
        SocketEvent::Closed {
            code: 1008,
            reason: reason.to_owned(),
        }
    );
}

#[tokio::test]
async fn ws_route_refusal_frame_and_1008_close_when_disabled() {
    let socket = Arc::new(ScriptedSocket::new(
        "/openai/v1/realtime",
        "",
        Some("realtime"),
    ));
    let relay = RecordingRelay::new();
    let allowlists = StaticAllowlists::new(vec![vec!["gpt-4o".to_owned()]]);
    let endpoint_credentials =
        SharedEndpointRouter::from(credentials(&[("OPENAI_API_KEY", "sk-test")]));
    let disable = settings(false);
    let socket_handle = Arc::clone(&socket);
    let response = Box::pin(openai_websocket_route(
        socket_handle,
        Some(user_key().expect("the test key builds")),
        "v1/realtime",
        OpenAiWebSocketDeps {
            relay: &relay,
            credentials: &endpoint_credentials,
            settings: &disable,
            allowlists: &allowlists,
        },
    ))
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_refusal(
        &socket.events(),
        Some("realtime"),
        DISABLED_WS_MESSAGE,
        DISABLED_WS_CLOSE_REASON,
    );
    assert!(relay.calls().is_empty());
    assert_eq!(allowlists.calls(), 0);
}

#[tokio::test]
async fn ws_route_restricted_key_is_refused() {
    let socket = Arc::new(ScriptedSocket::new("/openai/v1/realtime", "", None));
    let relay = RecordingRelay::new();
    let allowlists = StaticAllowlists::new(vec![vec!["gpt-4o".to_owned()]]);
    let endpoint_credentials =
        SharedEndpointRouter::from(credentials(&[("OPENAI_API_KEY", "sk-test")]));
    let enabled = settings(true);
    let socket_handle = Arc::clone(&socket);
    Box::pin(openai_websocket_route(
        socket_handle,
        Some(user_key().expect("the test key builds")),
        "v1/realtime",
        OpenAiWebSocketDeps {
            relay: &relay,
            credentials: &endpoint_credentials,
            settings: &enabled,
            allowlists: &allowlists,
        },
    ))
    .await;
    let events = socket.events();
    assert_refusal(
        &events,
        None,
        RESTRICTED_WS_MESSAGE,
        RESTRICTED_WS_CLOSE_REASON,
    );
    assert!(relay.calls().is_empty());
}

#[tokio::test]
async fn ws_route_missing_key_closes_1011_without_accept() {
    let socket = Arc::new(ScriptedSocket::new("/openai/v1/realtime", "", None));
    let relay = RecordingRelay::new();
    let allowlists = StaticAllowlists::new(Vec::new());
    let endpoint_credentials = SharedEndpointRouter::from(credentials(&[]));
    let enabled = settings(true);
    let socket_handle = Arc::clone(&socket);
    Box::pin(openai_websocket_route(
        socket_handle,
        Some(user_key().expect("the test key builds")),
        "v1/realtime",
        OpenAiWebSocketDeps {
            relay: &relay,
            credentials: &endpoint_credentials,
            settings: &enabled,
            allowlists: &allowlists,
        },
    ))
    .await;
    assert_eq!(
        socket.events(),
        vec![SocketEvent::Closed {
            code: 1011,
            reason: MISSING_OPENAI_KEY.to_owned(),
        }]
    );
    assert!(relay.calls().is_empty());
}

#[tokio::test]
async fn ws_route_failed_allowlist_read_closes_1011_without_accept() {
    let socket = Arc::new(ScriptedSocket::new("/openai/v1/realtime", "", None));
    let relay = RecordingRelay::new();
    let endpoint_credentials =
        SharedEndpointRouter::from(credentials(&[("OPENAI_API_KEY", "sk-test")]));
    let enabled = settings(true);
    let socket_handle = Arc::clone(&socket);
    Box::pin(openai_websocket_route(
        socket_handle,
        Some(user_key().expect("the test key builds")),
        "v1/realtime",
        OpenAiWebSocketDeps {
            relay: &relay,
            credentials: &endpoint_credentials,
            settings: &enabled,
            allowlists: &UnreadableAllowlists,
        },
    ))
    .await;
    assert_eq!(
        socket.events(),
        vec![SocketEvent::Closed {
            code: 1011,
            reason: ALLOWLISTS_UNREAD.to_owned(),
        }]
    );
    assert!(relay.calls().is_empty());
}

#[tokio::test]
async fn ws_route_relays_with_bearer_and_wss_target() {
    let socket = Arc::new(ScriptedSocket::new("/openai/v1/realtime", "model=x", None));
    let relay = RecordingRelay::new();
    let allowlists = StaticAllowlists::new(Vec::new());
    let endpoint_credentials =
        SharedEndpointRouter::from(credentials(&[("OPENAI_API_KEY", "sk-test")]));
    let enabled = settings(true);
    let socket_handle = Arc::clone(&socket);
    Box::pin(openai_websocket_route(
        socket_handle,
        Some(user_key().expect("the test key builds")),
        "v1/realtime",
        OpenAiWebSocketDeps {
            relay: &relay,
            credentials: &endpoint_credentials,
            settings: &enabled,
            allowlists: &allowlists,
        },
    ))
    .await;
    assert_eq!(socket.events(), vec![SocketEvent::Accepted(None)]);
    let calls = relay.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].target, "wss://api.openai.com/v1/realtime?model=x");
    assert_eq!(
        calls[0]
            .custom_headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer sk-test")
    );
    assert!(!calls[0].forward_headers);
    assert_eq!(calls[0].endpoint.as_deref(), Some("/openai/v1/realtime"));
    assert!(calls[0].cost_per_request.is_none());
    assert!(!calls[0].accept_websocket);
}

#[tokio::test]
async fn ws_route_invalid_base_closes_1011() {
    let socket = Arc::new(ScriptedSocket::new("/openai/v1/realtime", "", None));
    let relay = RecordingRelay::new();
    let allowlists = StaticAllowlists::new(Vec::new());
    let endpoint_credentials = SharedEndpointRouter::from(credentials(&[
        ("OPENAI_API_KEY", "sk-test"),
        ("OPENAI_API_BASE", "not a url"),
    ]));
    let enabled = settings(true);
    let socket_handle = Arc::clone(&socket);
    Box::pin(openai_websocket_route(
        socket_handle,
        Some(user_key().expect("the test key builds")),
        "v1/realtime",
        OpenAiWebSocketDeps {
            relay: &relay,
            credentials: &endpoint_credentials,
            settings: &enabled,
            allowlists: &allowlists,
        },
    ))
    .await;
    assert_eq!(
        socket.events(),
        vec![SocketEvent::Closed {
            code: 1011,
            reason: INVALID_BASE_URL.to_owned(),
        }]
    );
    assert!(relay.calls().is_empty());
}

#[tokio::test]
async fn ws_route_without_a_key_closes_1011() {
    let socket = Arc::new(ScriptedSocket::new("/openai/v1/realtime", "", None));
    let relay = RecordingRelay::new();
    let allowlists = StaticAllowlists::new(Vec::new());
    let endpoint_credentials =
        SharedEndpointRouter::from(credentials(&[("OPENAI_API_KEY", "sk-test")]));
    let enabled = settings(true);
    let socket_handle = Arc::clone(&socket);
    Box::pin(openai_websocket_route(
        socket_handle,
        None,
        "v1/realtime",
        OpenAiWebSocketDeps {
            relay: &relay,
            credentials: &endpoint_credentials,
            settings: &enabled,
            allowlists: &allowlists,
        },
    ))
    .await;
    assert_eq!(
        socket.events(),
        vec![SocketEvent::Closed {
            code: 1011,
            reason: MISSING_OPENAI_KEY.to_owned(),
        }]
    );
}
