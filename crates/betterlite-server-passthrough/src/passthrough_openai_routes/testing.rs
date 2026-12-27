use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use super::socket::{
    AllowlistError, ClientFrame, ClientSocket, ModelAllowlistPort, RouteSocket, SocketError,
};
use crate::passthrough::websocket::WebSocketState;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SocketEvent {
    Accepted(Option<String>),
    Text(String),
    SentBytes(Vec<u8>),
    Closed { code: u16, reason: String },
}

pub struct ScriptedSocket {
    pub events: Mutex<Vec<SocketEvent>>,
    pub headers: HeaderMap,
    pub path: String,
    pub query: String,
    pub client_state: WebSocketState,
}

impl ScriptedSocket {
    #[must_use]
    pub fn new(path: &str, query: &str, subprotocols: Option<&str>) -> Self {
        let mut headers = HeaderMap::new();
        if let Some(value) =
            subprotocols.and_then(|text| HeaderValue::from_bytes(text.as_bytes()).ok())
        {
            headers.insert("sec-websocket-protocol", value);
        }
        Self {
            events: Mutex::new(Vec::new()),
            headers,
            path: path.to_owned(),
            query: query.to_owned(),
            client_state: WebSocketState::Connected,
        }
    }

    #[must_use]
    pub fn events(&self) -> Vec<SocketEvent> {
        match self.events.lock() {
            Ok(events) => events.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

#[async_trait]
impl ClientSocket for ScriptedSocket {
    async fn accept(&self) -> Result<(), SocketError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SocketEvent::Accepted(None));
        Ok(())
    }

    async fn receive(&self) -> Result<ClientFrame, SocketError> {
        Ok(ClientFrame::Disconnect)
    }

    async fn send_text(&self, text: &str) -> Result<(), SocketError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SocketEvent::Text(text.to_owned()));
        Ok(())
    }

    async fn send_bytes(&self, bytes: Bytes) -> Result<(), SocketError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SocketEvent::SentBytes(bytes.to_vec()));
        Ok(())
    }

    async fn close(&self, code: u16, reason: &str) -> Result<(), SocketError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SocketEvent::Closed {
                code,
                reason: reason.to_owned(),
            });
        Ok(())
    }

    fn headers(&self) -> HeaderMap {
        self.headers.clone()
    }

    fn client_state(&self) -> WebSocketState {
        self.client_state
    }
}

#[async_trait]
impl RouteSocket for ScriptedSocket {
    async fn accept_with_protocol(&self, subprotocol: Option<&str>) -> Result<(), SocketError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SocketEvent::Accepted(subprotocol.map(str::to_owned)));
        Ok(())
    }

    fn path(&self) -> &str {
        &self.path
    }

    fn query(&self) -> &str {
        &self.query
    }
}

pub struct StaticAllowlists {
    lists: Vec<Vec<String>>,
    calls: Mutex<usize>,
}

impl StaticAllowlists {
    #[must_use]
    pub const fn new(lists: Vec<Vec<String>>) -> Self {
        Self {
            lists,
            calls: Mutex::new(0),
        }
    }

    #[must_use]
    pub fn calls(&self) -> usize {
        match self.calls.lock() {
            Ok(calls) => *calls,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }
}

#[async_trait]
impl ModelAllowlistPort for StaticAllowlists {
    async fn model_allowlists(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Vec<Vec<String>>, AllowlistError> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        *calls = calls.saturating_add(1);
        drop(calls);
        Ok(self.lists.clone())
    }
}
