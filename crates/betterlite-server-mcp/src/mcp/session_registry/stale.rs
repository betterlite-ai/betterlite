use std::sync::PoisonError;

use axum::Json;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use serde::Serialize;
use tokio::time::Instant;

use super::tracking::Tracking as _;
use super::{IDLE_TIMEOUT, SessionRegistry};

mod tests;

pub enum StaleOutcome {
    Continue,
    Done(Response),
    StripHeader,
}

#[derive(Serialize)]
struct Terminated {
    message: &'static str,
}

#[derive(Serialize)]
struct AdminTerminated {
    error: &'static str,
    details: &'static str,
}

pub trait StaleSessions {
    fn is_admin_terminated(&self, id: &str, now: Instant) -> bool;
    fn forget_expired_admin_ids(&self, now: Instant);
    fn check_stale(&self, id: &str, method: &Method) -> StaleOutcome;
}

impl StaleSessions for SessionRegistry {
    fn is_admin_terminated(&self, id: &str, now: Instant) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(stamp) = state.admin.get_mut(id) else {
            drop(state);
            return false;
        };
        if now.saturating_duration_since(*stamp) >= IDLE_TIMEOUT {
            state.admin.shift_remove(id);
            drop(state);
            return false;
        }
        *stamp = now;
        drop(state);
        true
    }

    fn forget_expired_admin_ids(&self, now: Instant) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .admin
            .retain(|_, stamp| now.saturating_duration_since(*stamp) < IDLE_TIMEOUT);
    }

    fn check_stale(&self, id: &str, method: &Method) -> StaleOutcome {
        if self.transport.has_session(id) {
            return StaleOutcome::Continue;
        }
        if *method == Method::DELETE {
            self.remove_tracking(id);
            tracing::info!(
                "DELETE request for non-existent MCP session '{id}'. Returning success (idempotent DELETE)."
            );
            return StaleOutcome::Done(
                Json(Terminated {
                    message: "Session terminated successfully",
                })
                .into_response(),
            );
        }
        if self.is_admin_terminated(id, self.clock.now()) {
            return StaleOutcome::Done((StatusCode::NOT_FOUND, Json(AdminTerminated {
                error: "Not Found",
                details: "mcp-session-id was terminated by an administrator. Send initialize to start a new session.",
            })).into_response());
        }
        tracing::warn!(
            "MCP session ID '{id}' not found in this worker's memory. Stripping stale header to force new session creation."
        );
        StaleOutcome::StripHeader
    }
}
