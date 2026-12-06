mod route_socket;

use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket};
use bytes::Bytes;
use http::header::HeaderMap;
use http::request::Parts;
use tokio::sync::{Mutex as AsyncMutex, oneshot};

use crate::pass_through_lifecycle::websocket::{
    ClientFrame as RelayFrame, ClientSocket as RelaySocket, SocketError as RelayError,
};
use crate::passthrough::websocket::WebSocketState;

const NOT_CONNECTED: &str = "the WebSocket client is not connected";
const DISCONNECTED: &str = "the WebSocket client is disconnected";
const ALREADY_ACCEPTED: &str = "the WebSocket client was already accepted";
const CLOSED_BEFORE_ACCEPT: &str = "the WebSocket client was closed before it was accepted";
const ACCEPT_LOST: &str = "the WebSocket upgrade could not be delivered";
const UPGRADE_LOST: &str = "the client did not complete the WebSocket upgrade";
const CLOSE_AFTER_CLOSE: &str = "the WebSocket client was already closed";

#[derive(Clone, Copy, PartialEq, Eq)]
struct SocketStates {
    client: WebSocketState,
    application: WebSocketState,
}

// Starlette's WebSocket on top of axum's upgrade: the route runs first and accept answers the 101 later
pub struct AxumClientSocket {
    headers: HeaderMap,
    path: String,
    query: String,
    states: Mutex<SocketStates>,
    accept_signal: AsyncMutex<Option<oneshot::Sender<Option<String>>>>,
    upgraded: AsyncMutex<Option<oneshot::Receiver<WebSocket>>>,
    stream: AsyncMutex<Option<WebSocket>>,
}

impl AxumClientSocket {
    // step 1 of the bridge: the pending socket, the accept signal it reports on and the handed-over socket
    pub(super) fn pending_socket(
        parts: Parts,
    ) -> (
        Self,
        oneshot::Receiver<Option<String>>,
        oneshot::Sender<WebSocket>,
    ) {
        let (accept_signal, accept_receiver) = oneshot::channel();
        let (upgraded_sender, upgraded_receiver) = oneshot::channel();
        let socket = Self {
            headers: parts.headers,
            path: parts.uri.path().to_owned(),
            query: parts.uri.query().unwrap_or("").to_owned(),
            states: Mutex::new(SocketStates {
                client: WebSocketState::Connecting,
                application: WebSocketState::Connecting,
            }),
            accept_signal: AsyncMutex::new(Some(accept_signal)),
            upgraded: AsyncMutex::new(Some(upgraded_receiver)),
            stream: AsyncMutex::new(None),
        };
        (socket, accept_receiver, upgraded_sender)
    }

    async fn accept_socket(&self, subprotocol: Option<&str>) -> Result<(), RelayError> {
        self.check_accept_state()?;
        let pending_signal = self.accept_signal.lock().await.take();
        let Some(signal) = pending_signal else {
            return Err(RelayError {
                message: ALREADY_ACCEPTED.to_owned(),
            });
        };
        if signal.send(subprotocol.map(str::to_owned)).is_err() {
            return Err(RelayError {
                message: ACCEPT_LOST.to_owned(),
            });
        }
        let pending_upgrade = self.upgraded.lock().await.take();
        let Some(upgraded) = pending_upgrade else {
            return Err(RelayError {
                message: ACCEPT_LOST.to_owned(),
            });
        };
        let Ok(websocket) = upgraded.await else {
            return Err(RelayError {
                message: UPGRADE_LOST.to_owned(),
            });
        };
        let mut stream = self.stream.lock().await;
        *stream = Some(websocket);
        drop(stream);
        let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        states.client = WebSocketState::Connected;
        states.application = WebSocketState::Connected;
        drop(states);
        Ok(())
    }

    fn check_accept_state(&self) -> Result<(), RelayError> {
        let states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        let application = states.application;
        drop(states);
        match application {
            WebSocketState::Connected => Err(RelayError {
                message: ALREADY_ACCEPTED.to_owned(),
            }),
            WebSocketState::Disconnected => Err(RelayError {
                message: CLOSED_BEFORE_ACCEPT.to_owned(),
            }),
            WebSocketState::Connecting => Ok(()),
        }
    }

    async fn next_frame(&self) -> Result<RelayFrame, RelayError> {
        let states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        let disconnected = states.client == WebSocketState::Disconnected;
        drop(states);
        if disconnected {
            return Err(RelayError {
                message: DISCONNECTED.to_owned(),
            });
        }
        let mut stream = self.stream.lock().await;
        let Some(socket) = stream.as_mut() else {
            return Err(RelayError {
                message: NOT_CONNECTED.to_owned(),
            });
        };
        let received = socket.recv().await;
        drop(stream);
        match received {
            Some(Ok(Message::Text(text))) => Ok(RelayFrame::Text(text.as_str().to_owned())),
            Some(Ok(Message::Binary(bytes))) => Ok(RelayFrame::Binary(bytes)),
            Some(Ok(Message::Close(_))) | None => {
                self.disconnect_client();
                Ok(RelayFrame::Disconnect)
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => Ok(RelayFrame::Other),
            Some(Err(error)) => {
                self.disconnect_client();
                Err(RelayError {
                    message: format!("the WebSocket client receive failed: {error}"),
                })
            }
        }
    }

    fn disconnect_client(&self) {
        let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        states.client = WebSocketState::Disconnected;
        drop(states);
    }

    async fn write_message(&self, message: Message) -> Result<(), RelayError> {
        let states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        let application = states.application;
        drop(states);
        if application != WebSocketState::Connected {
            return Err(RelayError {
                message: NOT_CONNECTED.to_owned(),
            });
        }
        self.send_message(message).await
    }

    async fn send_message(&self, message: Message) -> Result<(), RelayError> {
        let mut stream = self.stream.lock().await;
        let Some(socket) = stream.as_mut() else {
            return Err(RelayError {
                message: NOT_CONNECTED.to_owned(),
            });
        };
        let sent = socket.send(message).await.map_err(|error| RelayError {
            message: format!("the WebSocket client send failed: {error}"),
        });
        drop(stream);
        sent
    }

    async fn write_close(&self, code: u16, reason: &str) -> Result<(), RelayError> {
        let application = {
            let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
            let application = states.application;
            states.application = WebSocketState::Disconnected;
            application
        };
        if application == WebSocketState::Disconnected {
            return Err(RelayError {
                message: CLOSE_AFTER_CLOSE.to_owned(),
            });
        }
        if application == WebSocketState::Connecting {
            return Ok(());
        }
        let close = CloseFrame {
            code,
            reason: Utf8Bytes::from(reason),
        };
        self.send_message(Message::Close(Some(close))).await
    }
}

#[async_trait]
impl RelaySocket for AxumClientSocket {
    async fn accept(&self) -> Result<(), RelayError> {
        self.accept_socket(None).await
    }

    async fn receive(&self) -> Result<RelayFrame, RelayError> {
        self.next_frame().await
    }

    async fn send_text(&self, text: &str) -> Result<(), RelayError> {
        self.write_message(Message::Text(Utf8Bytes::from(text)))
            .await
    }

    async fn send_bytes(&self, bytes: Bytes) -> Result<(), RelayError> {
        self.write_message(Message::Binary(bytes)).await
    }

    async fn close(&self, code: u16, reason: &str) -> Result<(), RelayError> {
        self.write_close(code, reason).await
    }

    fn headers(&self) -> HeaderMap {
        self.headers.clone()
    }

    fn client_state(&self) -> WebSocketState {
        self.states
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .client
    }

    fn application_state(&self) -> WebSocketState {
        self.states
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .application
    }
}
