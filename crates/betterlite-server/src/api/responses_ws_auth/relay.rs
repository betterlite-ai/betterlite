use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use betterlite_core::api::responses_ws_native::relay::backend::{BackendError, NativeWsBackend};
use betterlite_http::websocket_client::connection::{
    WebSocketConnection, WebSocketReceive, WebSocketReceiver, WebSocketSender,
};
use betterlite_http::websocket_client::error::WebSocketClientError;
use betterlite_logging::python_json::dumps;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_shapes::websocket::{
    PresidioGuardrailCallback, ResponsesWebSocketMessage,
};
use serde_json::value::RawValue;
use tokio::{sync::Mutex, time::timeout};

pub(super) struct Backend {
    sender: WebSocketSender,
    receiver: Mutex<WebSocketReceiver>,
    pub(super) first: Option<String>,
    sent: AtomicBool,
}

impl From<WebSocketConnection> for Backend {
    fn from(connection: WebSocketConnection) -> Self {
        Self {
            sender: connection.sender,
            receiver: Mutex::new(connection.receiver),
            first: None,
            sent: AtomicBool::new(false),
        }
    }
}

impl NativeWsBackend for Backend {
    type Error = WebSocketClientError;

    async fn recv_raw(&self) -> Result<ResponsesWebSocketMessage, BackendError<Self::Error>> {
        self.recv().await
    }

    async fn recv(&self) -> Result<ResponsesWebSocketMessage, BackendError<Self::Error>> {
        match self.receiver.lock().await.recv().await? {
            WebSocketReceive::Text(text) => Ok(ResponsesWebSocketMessage::Text(text)),
            WebSocketReceive::Binary(data) => Ok(ResponsesWebSocketMessage::Bytes(data.to_vec())),
            WebSocketReceive::Close(_) | WebSocketReceive::End => {
                Err(BackendError::Closed(WebSocketClientError::Protocol))
            }
        }
    }

    async fn send<'call>(&'call self, message: &'call str) -> Result<(), Self::Error> {
        // Only a rewritten first frame goes through json.dumps. Preserve client formatting otherwise.
        let rendered =
            if !self.sent.swap(true, Ordering::Relaxed) && self.first.as_deref() != Some(message) {
                serde_json::from_str::<Json>(message)
                    .ok()
                    .map(|value| dumps(&value))
            } else {
                None
            };
        timeout(
            Duration::from_secs(30),
            self.sender
                .send_text(rendered.as_deref().unwrap_or(message)),
        )
        .await
        .map_err(|_elapsed| WebSocketClientError::Timeout)?
    }

    async fn close(&self) -> Result<(), Self::Error> {
        timeout(Duration::from_secs(30), self.sender.close(1000, ""))
            .await
            .map_err(|_elapsed| WebSocketClientError::Timeout)?
    }
}

// B943 needs a callback type even when there are no Presidio callbacks.
pub(super) struct NoGuard;

impl PresidioGuardrailCallback for NoGuard {
    type Error = Infallible;
    type Settings = Infallible;
    fn presidio_settings(&self, _data: &BTreeMap<String, Box<RawValue>>) -> Option<Self::Settings> {
        None
    }
    fn check_pii<'call>(
        &'call self,
        text: &'call str,
        _output_parse_pii: bool,
        _presidio_config: Option<&'call Self::Settings>,
        _request_data: &'call BTreeMap<String, Box<RawValue>>,
    ) -> impl Future<Output = Result<String, Self::Error>> + Send + 'call {
        ready(Ok(text.to_owned()))
    }
}
