use async_trait::async_trait;
use axum::extract::ws::{Message, Utf8Bytes};
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    ClientFrame as RouteFrame, ClientSocket as RouteClientSocket, RouteSocket,
    SocketError as RouteError,
};
use bytes::Bytes;
use http::header::HeaderMap;

use super::AxumClientSocket;
use crate::pass_through_lifecycle::websocket::{
    ClientFrame as RelayFrame, SocketError as RelayError,
};

// B3628's routes see the same socket through their own traits; a ping or pong carries no route frame
#[async_trait]
impl RouteClientSocket for AxumClientSocket {
    async fn accept(&self) -> Result<(), RouteError> {
        self.accept_socket(None).await.map_err(RouteError::from)
    }

    async fn receive(&self) -> Result<RouteFrame, RouteError> {
        loop {
            let frame = self.next_frame().await.map_err(RouteError::from)?;
            match frame {
                RelayFrame::Text(text) => return Ok(RouteFrame::Text(text)),
                RelayFrame::Binary(bytes) => return Ok(RouteFrame::Binary(bytes)),
                RelayFrame::Disconnect => return Ok(RouteFrame::Disconnect),
                RelayFrame::Other => {}
            }
        }
    }

    async fn send_text(&self, text: &str) -> Result<(), RouteError> {
        self.write_message(Message::Text(Utf8Bytes::from(text)))
            .await
            .map_err(RouteError::from)
    }

    async fn send_bytes(&self, bytes: Bytes) -> Result<(), RouteError> {
        self.write_message(Message::Binary(bytes))
            .await
            .map_err(RouteError::from)
    }

    async fn close(&self, code: u16, reason: &str) -> Result<(), RouteError> {
        self.write_close(code, reason)
            .await
            .map_err(RouteError::from)
    }

    fn headers(&self) -> HeaderMap {
        self.headers.clone()
    }
}

#[async_trait]
impl RouteSocket for AxumClientSocket {
    async fn accept_with_protocol(&self, subprotocol: Option<&str>) -> Result<(), RouteError> {
        self.accept_socket(subprotocol)
            .await
            .map_err(RouteError::from)
    }

    fn path(&self) -> &str {
        &self.path
    }

    fn query(&self) -> &str {
        &self.query
    }
}

impl From<RelayError> for RouteError {
    fn from(error: RelayError) -> Self {
        Self {
            message: error.message,
        }
    }
}
