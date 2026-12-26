use async_trait::async_trait;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket};
use betterlite_core::api::realtime_backend_transport::error::ClientCloseError;
use betterlite_core::api::realtime_backend_transport::protocol::RealtimeClientSocket;
use betterlite_core::api::realtime_contracts::error::WebSocketError;
use std::time::Duration;
use tokio::time::timeout;

pub(super) struct Client(pub(super) WebSocket);

impl Client {
    async fn write(&mut self, frame: Message) -> Result<(), WebSocketError> {
        timeout(Duration::from_secs(30), self.0.send(frame))
            .await
            .map_err(|error| WebSocketError {
                message: error.to_string(),
            })?
            .map_err(|error| WebSocketError {
                message: error.to_string(),
            })
    }
}

#[async_trait]
impl RealtimeClientSocket for Client {
    async fn send_text(&mut self, data: &str) -> Result<(), WebSocketError> {
        self.write(Message::Text(Utf8Bytes::from(data.to_owned())))
            .await
    }
    async fn receive_text(&mut self) -> Result<String, WebSocketError> {
        loop {
            match self.0.recv().await {
                Some(Ok(Message::Text(text))) => return Ok(text.to_string()),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Binary(_))) => {
                    return Err(WebSocketError {
                        message: "Expected a realtime text frame".to_owned(),
                    });
                }
                Some(Err(error)) => {
                    return Err(WebSocketError {
                        message: error.to_string(),
                    });
                }
                Some(Ok(Message::Close(_))) | None => {
                    return Err(WebSocketError {
                        message: "Client disconnected".to_owned(),
                    });
                }
            }
        }
    }
    async fn close(&mut self, code: u16, reason: Option<&str>) -> Result<(), ClientCloseError> {
        let close = CloseFrame {
            code,
            reason: Utf8Bytes::from(reason.unwrap_or_default().to_owned()),
        };
        self.write(Message::Close(Some(close)))
            .await
            .map_err(|error| ClientCloseError::Other {
                message: error.message,
            })
    }
}
