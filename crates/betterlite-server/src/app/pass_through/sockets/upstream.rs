use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::proxy::{ProxyPolicy, ProxyRoute, ProxyServer};
use betterlite_core::api::realtime_contracts::close::CloseFrame;
use betterlite_http::websocket_client::connect as open_websocket;
use betterlite_http::websocket_client::connection::{
    WebSocketReceive, WebSocketReceiver, WebSocketSender,
};
use betterlite_http::websocket_client::error::WebSocketClientError;
use betterlite_http::websocket_client::request::{Keepalive, WebSocketRequest};
use betterlite_openai::realtime::message_cap::{MESSAGE_TOO_BIG_CODE, MESSAGE_TOO_BIG_REASON};
use bytes::Bytes;
use http::{HeaderName, HeaderValue};
use indexmap::IndexMap;
use tokio::sync::Mutex;
use url::Url;

use crate::pass_through_lifecycle::websocket::{
    ConnectError, SocketError, UpstreamConnector, UpstreamEvent, UpstreamSocket,
};

// websockets 15.0.1's client defaults, which LiteLLM's connect never overrides
const MAX_MESSAGE_SIZE: usize = 0x0010_0000;
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);
const NORMAL_CLOSE_CODE: u16 = 1000;

// B10211's client already caps messages, pings and maps close frames, so the relay's upstream side wraps it
pub struct TungsteniteConnector {
    pub proxy: Arc<ProxyPolicy>,
}

struct TungsteniteSocket {
    sender: WebSocketSender,
    receiver: Mutex<WebSocketReceiver>,
}

#[async_trait]
impl UpstreamConnector for TungsteniteConnector {
    async fn connect(
        &self,
        target: &Url,
        headers: &IndexMap<String, String>,
    ) -> Result<Box<dyn UpstreamSocket>, ConnectError> {
        let converted = handshake_headers(headers)?;
        let proxy = proxy_server(self.proxy.websocket_route(target))?;
        let request = WebSocketRequest {
            url: target.clone(),
            headers: &converted,
            tls: None,
            max_message_size: MAX_MESSAGE_SIZE,
            open_timeout: OPEN_TIMEOUT,
            keepalive: Some(Keepalive {
                interval: KEEPALIVE_INTERVAL,
                timeout: KEEPALIVE_TIMEOUT,
            }),
            proxy,
        };
        let connection = open_websocket(request)
            .await
            .map_err(|error| connect_failure(&error))?;
        Ok(Box::new(TungsteniteSocket {
            sender: connection.sender,
            receiver: Mutex::new(connection.receiver),
        }))
    }
}

// the provider key rides in these headers, so each value is marked secret before the handshake builds its request
pub(super) fn handshake_headers(
    headers: &IndexMap<String, String>,
) -> Result<Vec<(HeaderName, HeaderValue)>, ConnectError> {
    let mut converted = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|source| {
            ConnectError::Failed(format!(
                "the upstream WebSocket header name is not valid: {source}"
            ))
        })?;
        let mut header_value = HeaderValue::from_bytes(value.as_bytes()).map_err(|source| {
            ConnectError::Failed(format!(
                "the upstream WebSocket header value is not valid: {source}"
            ))
        })?;
        header_value.set_sensitive(true);
        converted.push((header_name, header_value));
    }
    Ok(converted)
}

// websockets dials an http proxy and refuses a SOCKS one without python-socks, and LiteLLM passes no proxy argument
fn proxy_server(route: Option<&ProxyRoute>) -> Result<Option<&ProxyServer>, ConnectError> {
    match route {
        None => Ok(None),
        Some(ProxyRoute::Forward(server)) => Ok(Some(server.as_ref())),
        Some(ProxyRoute::Unsupported { scheme }) => Err(ConnectError::Failed(format!(
            "the websocket proxy scheme {scheme} is not supported"
        ))),
        Some(ProxyRoute::Invalid { name }) => Err(ConnectError::Failed(format!(
            "the websocket proxy named {name} is not valid"
        ))),
    }
}

// websockets' InvalidStatus is the one refusal the relay reports apart from every other connect failure
fn connect_failure(error: &WebSocketClientError) -> ConnectError {
    let message = error.to_string();
    match error {
        WebSocketClientError::Status { status } => ConnectError::Rejected { status: *status },
        WebSocketClientError::Timeout
        | WebSocketClientError::Io(_)
        | WebSocketClientError::Tls
        | WebSocketClientError::ProxyStatus { .. }
        | WebSocketClientError::Capacity { .. }
        | WebSocketClientError::Url
        | WebSocketClientError::KeepaliveTimeout
        | WebSocketClientError::Protocol => ConnectError::Failed(message),
    }
}

#[async_trait]
impl UpstreamSocket for TungsteniteSocket {
    async fn send_text(&self, text: &str) -> Result<(), SocketError> {
        self.sender
            .send_text(text)
            .await
            .map_err(|error| send_failure(&error))
    }

    async fn send_bytes(&self, bytes: Bytes) -> Result<(), SocketError> {
        self.sender
            .send_binary(&bytes)
            .await
            .map_err(|error| send_failure(&error))
    }

    // B10211 raises Capacity once a message passes the cap, and the peer must still see websockets' 1009
    async fn recv(&self) -> Result<UpstreamEvent, SocketError> {
        let received = self.receiver.lock().await.recv().await;
        match received {
            Ok(WebSocketReceive::Text(text)) => Ok(UpstreamEvent::Text(text)),
            Ok(WebSocketReceive::Binary(bytes)) => Ok(UpstreamEvent::Binary(bytes)),
            Ok(WebSocketReceive::Close(close)) => Ok(UpstreamEvent::Closed(Some(CloseFrame {
                code: close.code,
                reason: close.reason,
            }))),
            Ok(WebSocketReceive::End) => Ok(UpstreamEvent::Closed(None)),
            Err(WebSocketClientError::Capacity { .. }) => {
                drop(
                    self.sender
                        .close(MESSAGE_TOO_BIG_CODE, MESSAGE_TOO_BIG_REASON)
                        .await,
                );
                Ok(UpstreamEvent::Closed(None))
            }
            Err(error) => Err(SocketError {
                message: format!("the upstream WebSocket receive failed: {error}"),
            }),
        }
    }

    async fn close(&self) -> Result<(), SocketError> {
        self.sender
            .close(NORMAL_CLOSE_CODE, "")
            .await
            .map_err(|error| send_failure(&error))
    }
}

fn send_failure(error: &WebSocketClientError) -> SocketError {
    SocketError {
        message: format!("the upstream WebSocket send failed: {error}"),
    }
}
