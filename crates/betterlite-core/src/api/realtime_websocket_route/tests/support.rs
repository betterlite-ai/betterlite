use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use thiserror::Error;

use crate::api::realtime_contracts::error::WebSocketError;
use crate::api::realtime_contracts::transport::{ClientWebSocket, ScopedWebSocket, WebSocketScope};
use crate::api::realtime_websocket_route::SessionReleases;

// every socket call and release in the order they ran, so a test reads the whole sequence at once
pub(super) type Journal = Arc<Mutex<Vec<String>>>;

#[derive(Debug, Error)]
#[error("{0} release failed")]
pub(super) struct ReleaseFailed(pub(super) &'static str);

pub(super) struct RecordingSocket {
    pub(super) scope: WebSocketScope,
    pub(super) journal: Journal,
    pub(super) send_fails: bool,
    pub(super) close_fails: bool,
}

impl ScopedWebSocket for RecordingSocket {
    fn scope(&self) -> &WebSocketScope {
        &self.scope
    }
}

#[async_trait]
impl ClientWebSocket for RecordingSocket {
    async fn send_text(&mut self, data: &str) -> Result<(), WebSocketError> {
        if self.send_fails {
            self.journal
                .lock()
                .unwrap()
                .push(String::from("send failed"));
            return Err(WebSocketError {
                message: String::from("the client is gone"),
            });
        }
        self.journal.lock().unwrap().push(format!("send {data}"));
        Ok(())
    }

    async fn receive_text(&mut self) -> Result<String, WebSocketError> {
        Ok(String::new())
    }

    async fn close(&mut self, code: u16, reason: Option<&str>) -> Result<(), WebSocketError> {
        let text = reason.unwrap_or_default();
        self.journal
            .lock()
            .unwrap()
            .push(format!("close {code} {text}"));
        if self.close_fails {
            return Err(WebSocketError {
                message: String::from("the close frame was not written"),
            });
        }
        Ok(())
    }
}

pub(super) struct RecordingReleases {
    pub(super) journal: Journal,
    pub(super) budget_fails: bool,
    pub(super) parallel_fails: bool,
}

#[async_trait]
impl SessionReleases for RecordingReleases {
    type Error = ReleaseFailed;

    async fn release_budget(&self) -> Result<(), ReleaseFailed> {
        self.journal.lock().unwrap().push(String::from("budget"));
        if self.budget_fails {
            return Err(ReleaseFailed("budget"));
        }
        Ok(())
    }

    async fn release_parallel(&self) -> Result<(), ReleaseFailed> {
        self.journal.lock().unwrap().push(String::from("parallel"));
        if self.parallel_fails {
            return Err(ReleaseFailed("parallel"));
        }
        Ok(())
    }
}

// a socket and releases that succeed, over one journal
pub(super) fn recorded() -> (RecordingSocket, RecordingReleases, Journal) {
    let journal = Journal::default();
    let socket = RecordingSocket {
        scope: WebSocketScope::default(),
        journal: Arc::clone(&journal),
        send_fails: false,
        close_fails: false,
    };
    let releases = RecordingReleases {
        journal: Arc::clone(&journal),
        budget_fails: false,
        parallel_fails: false,
    };
    (socket, releases, journal)
}

// the given pairs as owned text, in order and with repeats kept, as scope headers hold them
pub(super) fn owned_pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

// an ordered map of the given pairs, the shape a projection answers
pub(super) fn pairs(items: &[(&str, &str)]) -> IndexMap<String, String> {
    owned_pairs(items).into_iter().collect()
}

pub(super) fn entries(journal: &Journal) -> Vec<String> {
    journal.lock().unwrap().clone()
}

// the JSON of a "send <event>" entry, so a test compares the event and not its spacing
pub(super) fn sent_event(entry: &str) -> Json {
    serde_json::from_str(entry.strip_prefix("send ").unwrap()).unwrap()
}
