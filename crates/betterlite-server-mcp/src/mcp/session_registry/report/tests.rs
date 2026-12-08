#![cfg(test)]

use std::process;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use futures_util::StreamExt as _;
use rmcp::ServerHandler;
use tokio::time::{Instant, advance, timeout};

use super::{Reporting as _, group_counts, session_row};
use crate::mcp::auth_user::McpAuthFields;
use crate::mcp::session_auth::SessionAuth;
use crate::mcp::session_registry::ClientInfo;
use crate::mcp::session_registry::tests::{live, registration, registry};
use crate::mcp::session_registry::tracking::{RequestGuard, Tracking as _};
use crate::mcp_toolsets_and_sessions::models::MCPGatewaySession;
use crate::mcp_toolsets_and_sessions::ports::{SessionReport as _, SessionTermination as _};

struct Handler;
impl ServerHandler for Handler {}

fn assert_identity(row: &MCPGatewaySession) {
    assert_eq!(row.client_name.as_deref(), Some("test-client"));
    assert_eq!(row.client_version.as_deref(), Some("2"));
    assert_eq!(row.user_id.as_deref(), Some("test-user"));
    assert_eq!(row.user_email.as_deref(), Some("test@example.org"));
    assert_eq!(row.key_alias.as_deref(), Some("test-key"));
    assert_eq!(row.team_id.as_deref(), Some("test-team"));
    assert_eq!(row.team_alias.as_deref(), Some("test-team-alias"));
    assert_eq!(row.client_ip.as_deref(), Some("192.0.2.1"));
}

fn grouped_fixture(base: &MCPGatewaySession) -> Vec<MCPGatewaySession> {
    [
        None,
        Some("z"),
        Some(""),
        Some(""),
        Some("a"),
        Some("z"),
        None,
        Some("a"),
        Some("b"),
        Some("b"),
        Some("b"),
    ]
    .into_iter()
    .map(|name| {
        let mut row = base.clone();
        row.client_name = name.map(str::to_owned);
        row
    })
    .collect()
}

#[tokio::test(start_paused = true)]
async fn report_projects_live_fields_and_counts() {
    let registry = registry();
    let id = live(&registry, "test-owner").await;
    let mut entry = registration("test-owner");
    entry.client_info = Some(ClientInfo {
        name: "test-client".to_owned(),
        version: "2".to_owned(),
    });
    let mut guard = registry.begin_request(&id);
    registry.register(&id, entry, &mut guard);
    let dead = live(&registry, "test-owner").await;
    assert!(registry.transport.terminate(&dead));
    advance(Duration::from_secs(3)).await;
    let report = registry.report();
    assert_eq!(report.worker_pid, i64::from(process::id()));
    assert_eq!(report.total_sessions, 1);
    let row = report.sessions.first().unwrap();
    assert_eq!(
        row.session_id_prefix,
        id.chars().take(8).collect::<String>()
    );
    assert_identity(row);
    assert_eq!(row.idle_seconds.to_bits(), 3.0_f64.to_bits());
    assert_eq!(row.in_flight_requests, 1);
    assert_eq!(
        report.by_client.first().unwrap().label.as_deref(),
        Some("test-client")
    );
    assert_eq!(
        report.by_user.first().unwrap().label.as_deref(),
        Some("test-user")
    );
    registry.finish(guard, false);
}

#[tokio::test(start_paused = true)]
async fn report_missing_fields_future_and_missing_stamps() {
    let registry = registry();
    let id = live(&registry, "test-owner").await;
    let mut entry = registration("test-owner");
    entry.auth = SessionAuth::new(McpAuthFields::default());
    let mut guard = RequestGuard::default();
    registry.register(&id, entry, &mut guard);
    registry.finish(guard, false);
    let past = Instant::now();
    advance(Duration::from_secs(1)).await;
    registry.touch(&id);
    let report = registry.sessions_report(past);
    let row = report.sessions.first().unwrap();
    assert_eq!(row.idle_seconds.to_bits(), 0.0_f64.to_bits());
    assert_eq!(row.in_flight_requests, 0);
    assert!(row.client_name.is_none() && row.client_version.is_none());
    assert!(row.user_id.is_none() && row.user_email.is_none() && row.key_alias.is_none());
    assert!(row.team_id.is_none() && row.team_alias.is_none() && row.client_ip.is_none());
    registry.state.lock().unwrap().last_seen.shift_remove(&id);
    advance(Duration::from_secs(1)).await;
    let unstamped = registry.report();
    assert_eq!(
        unstamped.sessions.first().unwrap().idle_seconds.to_bits(),
        0.0_f64.to_bits()
    );
    registry.remove_tracking(&id);
    assert_eq!(registry.report().total_sessions, 0);
    assert!(registry.transport.has_session(&id));
}

#[tokio::test(start_paused = true)]
async fn grouping_orders_count_then_labels_then_none() {
    let registry = registry();
    let _id = live(&registry, "test-owner").await;
    let base = registry.report().sessions.pop().unwrap();
    let sessions = grouped_fixture(&base);
    let groups = group_counts(&sessions, |row| row.client_name.as_deref());
    let labels: Vec<_> = groups
        .iter()
        .map(|group| (group.label.as_deref(), group.count))
        .collect();
    assert_eq!(
        labels,
        [
            (Some("b"), 3),
            (Some(""), 2),
            (Some("a"), 2),
            (Some("z"), 2),
            (None, 2)
        ]
    );
    assert!(group_counts(&[], |row| row.user_id.as_deref()).is_empty());
}

#[tokio::test(start_paused = true)]
async fn termination_selects_live_rows_and_preserves_snapshot() {
    let registry = registry();
    let selected = live(&registry, "test-owner").await;
    let other = live(&registry, "test-owner").await;
    let dead = live(&registry, "test-owner").await;
    assert!(registry.transport.terminate(&dead));
    let request = registry.begin_request(&selected);
    advance(Duration::from_secs(4)).await;
    let prefix: String = selected.chars().take(8).collect();
    let refused = registry.terminate_sessions(Some(&prefix), Some("test-missing"));
    assert_eq!(refused.terminated_sessions, 0);
    let report = registry.terminate(Some(&prefix), Some("test-user")).await;
    assert_eq!(report.worker_pid, i64::from(process::id()));
    assert_eq!(report.terminated_sessions, 1);
    assert_eq!(
        report.sessions.first().unwrap().idle_seconds.to_bits(),
        4.0_f64.to_bits()
    );
    assert_eq!(report.sessions.first().unwrap().in_flight_requests, 1);
    assert!(!registry.transport.has_session(&selected));
    assert!(registry.transport.has_session(&other));
    assert!(registry.session_auth(&selected).is_none());
    assert!(registry.state.lock().unwrap().admin.contains_key(&selected));
    registry.finish(request, false);
    assert_eq!(
        registry
            .terminate_sessions(None, Some("test-user"))
            .terminated_sessions,
        1
    );
    assert!(!registry.state.lock().unwrap().admin.contains_key(&dead));
    assert_eq!(registry.report().total_sessions, 0);
}

#[tokio::test(start_paused = true)]
async fn termination_without_key_requires_no_user_selector() {
    let registry = registry();
    let id = live(&registry, "test-owner").await;
    let mut entry = registration("test-owner");
    entry.auth = SessionAuth::new(McpAuthFields::default());
    let mut request = RequestGuard::default();
    registry.register(&id, entry, &mut request);
    registry.finish(request, false);
    assert_eq!(
        registry
            .terminate_sessions(Some(&id), Some("test-user"))
            .terminated_sessions,
        0
    );
    assert_eq!(
        registry
            .terminate_sessions(Some("test-no-match"), None)
            .terminated_sessions,
        0
    );
    assert_eq!(
        registry.terminate_sessions(None, None).terminated_sessions,
        1
    );
    assert_eq!(
        registry.terminate_sessions(None, None).terminated_sessions,
        0
    );
}

#[tokio::test(start_paused = true)]
async fn admin_termination_closes_open_streams_and_expires_marks() {
    let registry = registry();
    let id = live(&registry, "test-owner").await;
    let request = Request::builder()
        .method("GET")
        .header("accept", "text/event-stream")
        .header("mcp-session-id", &id)
        .body(Body::empty())
        .unwrap();
    let response = registry.transport.handle(request, Handler).await;
    let mut stream = response.into_body().into_data_stream();
    registry
        .state
        .lock()
        .unwrap()
        .admin
        .insert("test-old".to_owned(), Instant::now());
    advance(Duration::from_mins(30)).await;
    let closed = registry.terminate_sessions(None, None);
    assert_eq!(closed.terminated_sessions, 1);
    assert!(
        timeout(Duration::from_secs(1), stream.next())
            .await
            .unwrap()
            .is_none()
    );
    let state = registry.state.lock().unwrap();
    assert!(!state.admin.contains_key("test-old"));
    assert_eq!(state.admin.get(&id), Some(&Instant::now()));
    drop(state);
}

#[tokio::test(start_paused = true)]
async fn row_uses_characters_and_preserves_empty_fields() {
    let registry = registry();
    let mut entry = registration("test-owner");
    entry.client_info = Some(ClientInfo {
        name: String::new(),
        version: String::new(),
    });
    let auth = entry.auth.clone();
    let mut guard = RequestGuard::default();
    registry.register("test-\u{e9}\u{6f22}\u{1f642}tail", entry, &mut guard);
    let state = registry.state.lock().unwrap();
    let row = session_row(
        &state,
        "test-\u{e9}\u{6f22}\u{1f642}tail",
        &auth,
        Instant::now(),
    );
    assert_eq!(row.session_id_prefix, "test-\u{e9}\u{6f22}\u{1f642}");
    assert_eq!(row.client_name.as_deref(), Some(""));
    assert_eq!(row.client_version.as_deref(), Some(""));
    let short = session_row(&state, "test-", &auth, Instant::now());
    drop(state);
    assert_eq!(short.session_id_prefix, "test-");
    registry.finish(guard, false);
}
