use betterlite_core::api::responses_ws_frame_policy::RequestData;
use std::mem::take;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::OnceCell;

use betterlite_core::api::responses_ws_native::relay::backend::{BackendError, NativeWsBackend};
use betterlite_http::websocket_client::connection::{
    WebSocketConnection, WebSocketReceive, WebSocketReceiver, WebSocketSender,
};
use betterlite_http::websocket_client::error::WebSocketClientError;
use betterlite_logging::python_json::dumps;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_shapes::websocket::ResponsesWebSocketMessage;
use tokio::{sync::Mutex, time::timeout};

pub(super) struct Backend<'data> {
    pub(super) shared: OnceCell<&'data Mutex<RequestData>>,
    pub(super) pending: Mutex<RequestData>,
    sender: WebSocketSender,
    receiver: Mutex<WebSocketReceiver>,
    pub(super) first: Option<String>,
    sent: AtomicBool,
}

impl From<WebSocketConnection> for Backend<'_> {
    fn from(connection: WebSocketConnection) -> Self {
        Self {
            sender: connection.sender,
            receiver: Mutex::new(connection.receiver),
            shared: OnceCell::new(),
            pending: Mutex::default(),
            first: None,
            sent: AtomicBool::new(false),
        }
    }
}

impl NativeWsBackend for Backend<'_> {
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
        // Masking borrows the session data. Publish its tokens once the relay releases the lock, before the provider can reply.
        let changes = take(&mut *self.pending.lock().await);
        if !changes.is_empty()
            && let Some(data) = self.shared.get()
        {
            data.lock().await.extend(changes);
        }
        // Only a rewritten first frame goes through json.dumps. Preserve client formatting otherwise.
        let rendered =
            if !self.sent.swap(true, Ordering::Relaxed) && self.first.as_deref() != Some(message) {
                serde_json::from_str::<Json>(message)
                    .ok()
                    .map(|value| dumps(&value))
            } else {
                None
            };
        let text = rendered.as_deref().unwrap_or(message);
        timeout(Duration::from_secs(30), self.sender.send_text(text))
            .await
            .map_err(|_elapsed| WebSocketClientError::Timeout)?
    }

    async fn close(&self) -> Result<(), Self::Error> {
        timeout(Duration::from_secs(30), self.sender.close(1000, ""))
            .await
            .map_err(|_elapsed| WebSocketClientError::Timeout)?
    }
}
