use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError};

use tokio::sync::Mutex;
use tokio::time::{Instant, sleep};

use super::stale::StaleSessions as _;
use super::{ClientInfo, IDLE_TIMEOUT, MAX_SESSIONS_PER_OWNER, SessionRegistry, TrackingState};
use crate::mcp::session_auth::SessionAuth;
use crate::mcp::stream_transport::StreamTransport;

mod tests;

pub struct Registration {
    pub auth: SessionAuth,
    pub owner: String,
    pub client_info: Option<ClientInfo>,
}

#[derive(Default)]
#[must_use]
pub struct RequestGuard {
    ids: BTreeSet<String>,
}

pub trait Tracking {
    fn register(&self, id: &str, entry: Registration, guard: &mut RequestGuard);
    fn remove_tracking(&self, id: &str);
    fn session_auth(&self, id: &str) -> Option<SessionAuth>;
    fn owner_of(&self, id: &str) -> Option<String>;
    fn touch(&self, id: &str);
    fn session_lock(&self, id: &str) -> Arc<Mutex<()>>;
    fn begin_request(&self, id: &str) -> RequestGuard;
    fn finish(&self, guard: RequestGuard, method_is_delete: bool);
    fn purge_expired(&self, now: Instant);
    fn enforce_owner_cap(&self, owner: &str) -> bool;
}

impl Tracking for SessionRegistry {
    fn register(&self, id: &str, entry: Registration, guard: &mut RequestGuard) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        count_request(&mut state, guard, id);
        state.auth.insert(id.to_owned(), entry.auth);
        state.last_seen.insert(id.to_owned(), self.clock.now());
        state.owners.insert(id.to_owned(), entry.owner);
        if let Some(client) = entry.client_info {
            state.clients.insert(id.to_owned(), client);
        }
    }

    fn remove_tracking(&self, id: &str) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
    }

    fn session_auth(&self, id: &str) -> Option<SessionAuth> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .auth
            .get(id)
            .cloned()
    }

    fn owner_of(&self, id: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .owners
            .get(id)
            .cloned()
    }

    fn touch(&self, id: &str) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last_seen
            .insert(id.to_owned(), self.clock.now());
    }

    fn session_lock(&self, id: &str) -> Arc<Mutex<()>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(state.locks.entry(id.to_owned()).or_default())
    }

    fn begin_request(&self, id: &str) -> RequestGuard {
        let mut guard = RequestGuard::default();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        count_request(&mut state, &mut guard, id);
        drop(state);
        guard
    }

    fn finish(&self, guard: RequestGuard, method_is_delete: bool) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for id in guard.ids {
            let remaining = state
                .active
                .get(&id)
                .copied()
                .unwrap_or(0)
                .saturating_sub(1);
            if remaining > 0 {
                state.active.insert(id.clone(), remaining);
            } else {
                state.active.shift_remove(&id);
            }
            if remaining <= 0 && !state.auth.contains_key(&id) {
                state.locks.shift_remove(&id);
            }
            if !method_is_delete && state.auth.contains_key(&id) {
                state.last_seen.insert(id, self.clock.now());
            }
        }
    }

    fn purge_expired(&self, now: Instant) {
        let expired: Vec<String> = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .last_seen
                .iter()
                .filter(|(id, seen)| {
                    now.saturating_duration_since(**seen) >= IDLE_TIMEOUT
                        || !self.transport.has_session(id)
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in expired {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            // B8721 closes synchronously, so admission cannot race between this check and removal.
            if state.active.get(&id).copied().unwrap_or(0) > 0 {
                continue;
            }
            self.transport.terminate(&id);
            state.remove(&id);
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let orphans: Vec<String> = state
            .last_seen
            .keys()
            .filter(|id| !state.auth.contains_key(*id))
            .cloned()
            .collect();
        for id in orphans {
            state.remove(&id);
        }
        drop(state);
        self.forget_expired_admin_ids(now);
    }

    fn enforce_owner_cap(&self, owner: &str) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut candidates = owned_live(&state, &self.transport, owner);
        candidates.sort_by_key(|id| state.last_seen.get(id).copied());
        for id in candidates {
            if owned_live(&state, &self.transport, owner).len() < MAX_SESSIONS_PER_OWNER {
                break;
            }
            if state.active.get(&id).copied().unwrap_or(0) > 0 {
                continue;
            }
            self.transport.terminate(&id);
            state.remove(&id);
        }
        let below_cap = owned_live(&state, &self.transport, owner).len() < MAX_SESSIONS_PER_OWNER;
        drop(state);
        below_cap
    }
}

impl SessionRegistry {
    pub async fn run_cleanup(&self) -> ! {
        loop {
            sleep(IDLE_TIMEOUT).await;
            self.purge_expired(self.clock.now());
        }
    }
}

fn owned_live(state: &TrackingState, transport: &StreamTransport, owner: &str) -> Vec<String> {
    state
        .owners
        .iter()
        .filter(|(id, stored)| stored.as_str() == owner && transport.has_session(id))
        .map(|(id, _)| id.clone())
        .collect()
}

fn count_request(state: &mut TrackingState, guard: &mut RequestGuard, id: &str) {
    if guard.ids.insert(id.to_owned()) {
        let count = state.active.entry(id.to_owned()).or_default();
        *count = count.saturating_add(1);
    }
}
