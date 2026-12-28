use std::sync::{Mutex, PoisonError};

use betterlite_core::api::realtime_contracts::close::CloseFrame;
use chrono::Utc;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use indexmap::IndexMap;
use url::Url;

use super::call::{RelayCall, RelayView};
use super::failure::SessionFailure;
use super::loops::{Link, pump};
use super::session::Session;
use super::setup::WEBSOCKET_METHOD;
use super::success::finish_success;
use super::{ClientSocket, SocketError, WebSocketArgs, WebSocketRelay};
use betterlite_server_passthrough::passthrough::websocket::{
    WebSocket, client_socket_is_open, truncated_close_reason, upstream_close_to_relay,
};

const FINAL_CLOSE_CODE: u16 = 1000;

// the upstream the relay opened: the parsed target, the headers it connects with and the same headers as a map
pub(super) struct RunTarget {
    pub(super) url: Url,
    pub(super) headers: IndexMap<String, String>,
    pub(super) request_headers: HeaderMap,
    pub(super) method: Method,
}

impl RunTarget {
    // websockets validates the URL and the headers while building the handshake, before any frame moves
    fn build(args: &WebSocketArgs, session: &Mutex<Session>) -> Result<Self, SessionFailure> {
        let url = Url::parse(&args.target)
            .map_err(|source| SessionFailure::Unexpected(source.to_string()))?;
        let headers = session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upstream_headers
            .clone();
        let request_headers = header_map(&headers)?;
        let method = Method::from_bytes(WEBSOCKET_METHOD.as_bytes())
            .map_err(|source| SessionFailure::Unexpected(source.to_string()))?;
        Ok(Self {
            url,
            headers,
            request_headers,
            method,
        })
    }
}

pub(super) async fn run(
    relay: &WebSocketRelay,
    call: &RelayCall<'_>,
    session: &Mutex<Session>,
    view: &RelayView<'_>,
) -> Result<(), SessionFailure> {
    tracing::debug!(
        "WebSocket passthrough ({}): Establishing upstream connection to {}",
        view.endpoint,
        call.args.target
    );
    let target = RunTarget::build(call.args, session)?;
    let upstream = relay
        .deps
        .connector
        .connect(&target.url, &target.headers)
        .await
        .map_err(SessionFailure::from)?;
    tracing::info!(
        "WebSocket passthrough ({}): Upstream connection established successfully",
        view.endpoint
    );
    let link = Link {
        client: call.client,
        upstream: upstream.as_ref(),
        session,
        view,
    };
    let close = match pump(&link).await {
        Ok(close) => close,
        Err(error) => {
            drop(upstream.close().await);
            return Err(SessionFailure::from(error));
        }
    };
    relay_close(call.client, close)
        .await
        .map_err(SessionFailure::from)?;
    let end_time = Utc::now().fixed_offset();
    finish_success(relay, call, session, &target, end_time)
}

// the finally block: a client that is still open gets LiteLLM's plain close, whatever ended the session
pub(super) async fn final_close(client: &dyn ClientSocket) {
    if !client_socket_is_open(socket_of(client)) {
        return;
    }
    if let Err(error) = client.close(FINAL_CLOSE_CODE, "").await {
        tracing::error!("the WebSocket client could not be closed: {error}");
    }
}

async fn relay_close(
    client: &dyn ClientSocket,
    close: Option<CloseFrame>,
) -> Result<(), SocketError> {
    let Some(relay) = upstream_close_to_relay(close) else {
        return Ok(());
    };
    if !client_socket_is_open(socket_of(client)) {
        return Ok(());
    }
    client
        .close(relay.code, &truncated_close_reason(&relay.reason))
        .await
}

pub(super) fn socket_of(client: &dyn ClientSocket) -> WebSocket {
    WebSocket {
        client_state: client.client_state(),
        application_state: client.application_state(),
    }
}

fn header_map(headers: &IndexMap<String, String>) -> Result<HeaderMap, SessionFailure> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|source| {
            SessionFailure::Unexpected(format!("the upstream header is not valid: {source}"))
        })?;
        let header_value = HeaderValue::from_bytes(value.as_bytes()).map_err(|source| {
            SessionFailure::Unexpected(format!("the upstream header is not valid: {source}"))
        })?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}
