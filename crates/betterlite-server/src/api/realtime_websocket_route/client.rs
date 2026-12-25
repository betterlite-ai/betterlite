use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::realtime_backend_transport::error::ClientCloseError;
use betterlite_core::api::realtime_backend_transport::protocol::RealtimeClientSocket;
use betterlite_core::api::realtime_contracts::error::WebSocketError;
use betterlite_server_passthrough::passthrough_openai_routes::socket::{ClientFrame, RouteSocket};

const BINARY_FRAME: &str = "the realtime client sent a binary frame where text was expected";
const DISCONNECTED: &str = "the realtime client disconnected";

// Starlette's receive_text, send_text and close over the accepted route socket, which the relay shares with the route
pub(super) struct RouteClient {
    pub(super) socket: Arc<dyn RouteSocket>,
}

#[async_trait]
impl RealtimeClientSocket for RouteClient {
    async fn send_text(&mut self, data: &str) -> Result<(), WebSocketError> {
        let sent = self.socket.send_text(data).await;
        sent.map_err(|error| WebSocketError {
            message: error.message,
        })
    }

    // receive_text raises on a disconnect and on a frame without text, so neither reaches the relay as a message
    async fn receive_text(&mut self) -> Result<String, WebSocketError> {
        let message = match self.socket.receive().await {
            Ok(ClientFrame::Text(text)) => return Ok(text),
            Ok(ClientFrame::Binary(_bytes)) => BINARY_FRAME.to_owned(),
            Ok(ClientFrame::Disconnect) => DISCONNECTED.to_owned(),
            Err(error) => error.message,
        };
        Err(WebSocketError { message })
    }

    // a close the socket refuses is the RuntimeError Starlette raises once a close was sent or the response completed
    async fn close(&mut self, code: u16, reason: Option<&str>) -> Result<(), ClientCloseError> {
        let closed = self.socket.close(code, reason.unwrap_or_default()).await;
        closed.map_err(|error| ClientCloseError::Runtime {
            message: error.message,
        })
    }
}
