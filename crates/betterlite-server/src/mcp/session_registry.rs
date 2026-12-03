use std::sync::{Arc, Mutex};
use std::time::Duration;

use indexmap::IndexMap;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;

use super::session_auth::SessionAuth;
use super::stream_transport::StreamTransport;

pub mod report;
pub mod stale;
mod tests;
pub mod tracking;

pub const IDLE_TIMEOUT: Duration = Duration::from_secs(1800);
pub const MAX_SESSIONS_PER_OWNER: usize = 100;

pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

pub struct SessionRegistry {
    pub transport: Arc<StreamTransport>,
    pub clock: Arc<dyn Clock>,
    pub state: Mutex<TrackingState>,
}

#[derive(Default)]
pub struct TrackingState {
    auth: IndexMap<String, SessionAuth>,
    last_seen: IndexMap<String, Instant>,
    owners: IndexMap<String, String>,
    locks: IndexMap<String, Arc<AsyncMutex<()>>>,
    active: IndexMap<String, i64>,
    clients: IndexMap<String, ClientInfo>,
    admin: IndexMap<String, Instant>,
}

impl TrackingState {
    fn remove(&mut self, id: &str) {
        self.auth.shift_remove(id);
        self.last_seen.shift_remove(id);
        self.owners.shift_remove(id);
        self.locks.shift_remove(id);
        self.active.shift_remove(id);
        self.clients.shift_remove(id);
    }
}
