use std::collections::BTreeMap;
use std::process;
use std::sync::PoisonError;

use async_trait::async_trait;
use betterlite_auth::key_context::view::token_view;
use betterlite_auth::session_token_codec::record::SessionRecord;
use tokio::time::Instant;

use super::stale::StaleSessions as _;
use super::{SessionRegistry, TrackingState};
use crate::mcp::session_auth::SessionAuth;
use crate::mcp_toolsets_and_sessions::models::{
    MCPGatewaySession, MCPGatewaySessionGroupCount, MCPGatewaySessionsResponse,
    SESSION_ID_PREFIX_MIN_LENGTH, SessionsTerminateResponse,
};
use crate::mcp_toolsets_and_sessions::ports::{SessionReport, SessionTermination};

mod tests;

pub(crate) trait Reporting {
    fn sessions_report(&self, now: Instant) -> MCPGatewaySessionsResponse;
    fn terminate_sessions(
        &self,
        prefix: Option<&str>,
        user_id: Option<&str>,
    ) -> SessionsTerminateResponse;
}

impl Reporting for SessionRegistry {
    fn sessions_report(&self, now: Instant) -> MCPGatewaySessionsResponse {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let sessions: Vec<_> = state
            .auth
            .iter()
            .filter(|(id, _)| self.transport.has_session(id))
            .map(|(id, auth)| session_row(&state, id, auth, now))
            .collect();
        drop(state);
        MCPGatewaySessionsResponse {
            worker_pid: i64::from(process::id()),
            total_sessions: sessions
                .iter()
                .fold(0_i64, |count, _| count.saturating_add(1)),
            by_client: group_counts(&sessions, |session| session.client_name.as_deref()),
            by_user: group_counts(&sessions, |session| session.user_id.as_deref()),
            sessions,
        }
    }

    fn terminate_sessions(
        &self,
        prefix: Option<&str>,
        user_id: Option<&str>,
    ) -> SessionsTerminateResponse {
        let now = self.clock.now();
        self.forget_expired_admin_ids(now);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let targets: Vec<_> = state
            .auth
            .iter()
            .filter(|(id, _)| {
                self.transport.has_session(id) && prefix.is_none_or(|value| id.starts_with(value))
            })
            .map(|(id, auth)| (id.clone(), session_row(&state, id, auth, now)))
            .filter(|(_, row)| user_id.is_none_or(|value| row.user_id.as_deref() == Some(value)))
            .collect();
        for (id, _) in &targets {
            state.admin.insert(id.clone(), now);
            // B8721 removes and closes together; keep tracking locked until both are done.
            self.transport.terminate(id);
            state.remove(id);
            tracing::warn!("MCP session '{id}' terminated by an administrator.");
        }
        drop(state);
        SessionsTerminateResponse {
            worker_pid: i64::from(process::id()),
            terminated_sessions: targets
                .iter()
                .fold(0_i64, |count, _| count.saturating_add(1)),
            sessions: targets.into_iter().map(|(_, row)| row).collect(),
        }
    }
}

impl SessionReport for SessionRegistry {
    fn report(&self) -> MCPGatewaySessionsResponse {
        self.sessions_report(self.clock.now())
    }
}

#[async_trait]
impl SessionTermination for SessionRegistry {
    async fn terminate(
        &self,
        session_id_prefix: Option<&str>,
        user_id: Option<&str>,
    ) -> SessionsTerminateResponse {
        self.terminate_sessions(session_id_prefix, user_id)
    }
}

fn session_row(
    state: &TrackingState,
    id: &str,
    auth: &SessionAuth,
    now: Instant,
) -> MCPGatewaySession {
    let snapshot = auth.snapshot();
    let key = snapshot
        .user_api_key_auth
        .as_ref()
        .map(SessionRecord::from_auth);
    let client = state.clients.get(id);
    MCPGatewaySession {
        session_id_prefix: id.chars().take(SESSION_ID_PREFIX_MIN_LENGTH).collect(),
        client_name: client.map(|info| info.name.clone()),
        client_version: client.map(|info| info.version.clone()),
        user_id: key.as_ref().and_then(|identity| identity.user_id.clone()),
        user_email: snapshot
            .user_api_key_auth
            .as_ref()
            .and_then(|identity| token_view(identity).user_email),
        key_alias: key.as_ref().and_then(|identity| identity.key_alias.clone()),
        team_id: key.as_ref().and_then(|identity| identity.team_id.clone()),
        team_alias: key
            .as_ref()
            .and_then(|identity| identity.team_alias.clone()),
        client_ip: snapshot.client_ip,
        idle_seconds: now
            .saturating_duration_since(state.last_seen.get(id).copied().unwrap_or(now))
            .as_secs_f64(),
        in_flight_requests: state.active.get(id).copied().unwrap_or(0),
    }
}

pub(crate) fn group_counts<F>(
    sessions: &[MCPGatewaySession],
    label: F,
) -> Vec<MCPGatewaySessionGroupCount>
where
    F: Fn(&MCPGatewaySession) -> Option<&str>,
{
    let mut counts = BTreeMap::new();
    for session in sessions {
        let count = counts
            .entry(label(session).map(str::to_owned))
            .or_insert(0_i64);
        *count = count.saturating_add(1);
    }
    let mut groups: Vec<_> = counts
        .into_iter()
        .map(|(group_label, count)| MCPGatewaySessionGroupCount {
            label: group_label,
            count,
        })
        .collect();
    groups.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.label.is_none().cmp(&right.label.is_none()))
            .then_with(|| left.label.cmp(&right.label))
    });
    groups
}
