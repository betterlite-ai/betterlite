use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use super::socket::{ClientFrame, ClientSocket, ModelAllowlistPort, RouteSocket, SocketError};

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SocketEvent {
    Accepted(Option<String>),
    Text(String),
    SentBytes(Vec<u8>),
    Closed { code: u16, reason: String },
}

pub struct ScriptedSocket {
    events: Mutex<Vec<SocketEvent>>,
    headers: HeaderMap,
    path: String,
    query: String,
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
        }
    }

    #[must_use]
    pub fn events(&self) -> Vec<SocketEvent> {
        lock(&self.events).clone()
    }
}

#[async_trait]
impl ClientSocket for ScriptedSocket {
    async fn accept(&self) -> Result<(), SocketError> {
        lock(&self.events).push(SocketEvent::Accepted(None));
        Ok(())
    }

    async fn receive(&self) -> Result<ClientFrame, SocketError> {
        Ok(ClientFrame::Disconnect)
    }

    async fn send_text(&self, text: &str) -> Result<(), SocketError> {
        lock(&self.events).push(SocketEvent::Text(text.to_owned()));
        Ok(())
    }

    async fn send_bytes(&self, bytes: Bytes) -> Result<(), SocketError> {
        lock(&self.events).push(SocketEvent::SentBytes(bytes.to_vec()));
        Ok(())
    }

    async fn close(&self, code: u16, reason: &str) -> Result<(), SocketError> {
        lock(&self.events).push(SocketEvent::Closed {
            code,
            reason: reason.to_owned(),
        });
        Ok(())
    }

    fn headers(&self) -> HeaderMap {
        self.headers.clone()
    }
}

#[async_trait]
impl RouteSocket for ScriptedSocket {
    async fn accept_with_protocol(&self, subprotocol: Option<&str>) -> Result<(), SocketError> {
        lock(&self.events).push(SocketEvent::Accepted(subprotocol.map(str::to_owned)));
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
    pub fn new(lists: Vec<Vec<String>>) -> Self {
        Self {
            lists,
            calls: Mutex::new(0),
        }
    }

    #[must_use]
    pub fn calls(&self) -> usize {
        *lock(&self.calls)
    }
}

#[async_trait]
impl ModelAllowlistPort for StaticAllowlists {
    async fn model_allowlists(&self, _auth: &UserAPIKeyAuth) -> Vec<Vec<String>> {
        *lock(&self.calls) += 1;
        self.lists.clone()
    }
}
