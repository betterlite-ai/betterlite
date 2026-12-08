#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use tokio::task::{JoinSet, yield_now};
use tokio::time::{Instant, advance};

use super::{RequestGuard, Tracking as _};
use crate::mcp::auth_user::McpAuthFields;
use crate::mcp::session_auth::SessionAuth;
use crate::mcp::session_registry::tests::{live, registration, registry};
use crate::mcp::session_registry::{
    ClientInfo, IDLE_TIMEOUT, MAX_SESSIONS_PER_OWNER, SessionRegistry,
};

async fn populate(registry: &SessionRegistry, count: usize) -> Vec<String> {
    let mut ids = Vec::with_capacity(count);
    for _ in 0..count {
        ids.push(live(registry, "test-owner").await);
    }
    ids
}

fn finish_requests(registry: &SessionRegistry, requests: Vec<RequestGuard>) {
    for request in requests {
        registry.finish(request, false);
    }
}

#[tokio::test(start_paused = true)]
async fn registration_counts_once_and_retains_client_info() {
    let registry = registry();
    let mut guard = registry.begin_request("test-id");
    let mut first = registration("test-owner");
    first.client_info = Some(ClientInfo {
        name: "test-client".to_owned(),
        version: "2".to_owned(),
    });
    registry.register("test-id", first, &mut guard);
    advance(Duration::from_secs(3)).await;
    registry.register("test-id", registration("test-new"), &mut guard);
    let state = registry.state.lock().unwrap();
    assert_eq!(state.active.get("test-id"), Some(&1));
    assert_eq!(state.clients.get("test-id").unwrap().version, "2");
    assert_eq!(state.last_seen.get("test-id"), Some(&Instant::now()));
    drop(state);
    assert_eq!(registry.owner_of("test-id").as_deref(), Some("test-new"));
    assert_eq!(
        registry
            .session_auth("test-id")
            .unwrap()
            .snapshot()
            .client_ip
            .as_deref(),
        Some("192.0.2.1")
    );
    registry.finish(guard, false);
    assert!(registry.state.lock().unwrap().active.is_empty());
}

#[tokio::test(start_paused = true)]
async fn finish_handles_multiple_ids_and_delete() {
    let registry = registry();
    let started = Instant::now();
    let mut first = registry.begin_request("test-one");
    registry.register("test-one", registration("test-owner"), &mut first);
    registry.register("test-two", registration("test-owner"), &mut first);
    let second = registry.begin_request("test-one");
    advance(Duration::from_secs(1)).await;
    registry.finish(first, true);
    let state = registry.state.lock().unwrap();
    assert_eq!(state.active.get("test-one"), Some(&1));
    assert!(!state.active.contains_key("test-two"));
    assert_eq!(state.last_seen.get("test-one"), Some(&started));
    drop(state);
    registry.finish(second, false);
    assert_eq!(
        registry.state.lock().unwrap().last_seen.get("test-one"),
        Some(&Instant::now())
    );
    registry.touch("test-two");
    assert_eq!(
        registry.state.lock().unwrap().last_seen.get("test-two"),
        Some(&Instant::now())
    );
}

#[tokio::test(start_paused = true)]
async fn locks_and_removal_preserve_admin_marks() {
    let registry = registry();
    let original = registry.session_lock("test-id");
    assert!(Arc::ptr_eq(&original, &registry.session_lock("test-id")));
    let mut request = registry.begin_request("test-id");
    let mut entry = registration("test-owner");
    entry.client_info = Some(ClientInfo {
        name: "test-client".to_owned(),
        version: "1".to_owned(),
    });
    registry.register("test-id", entry, &mut request);
    registry
        .state
        .lock()
        .unwrap()
        .admin
        .insert("test-id".to_owned(), Instant::now());
    registry.remove_tracking("test-id");
    let state = registry.state.lock().unwrap();
    assert!(state.auth.is_empty() && state.last_seen.is_empty() && state.owners.is_empty());
    assert!(state.locks.is_empty() && state.active.is_empty() && state.clients.is_empty());
    assert!(state.admin.contains_key("test-id"));
    drop(state);
    registry.finish(request, false);
    assert!(registry.state.lock().unwrap().last_seen.is_empty());
    assert!(registry.state.lock().unwrap().active.is_empty());
    assert!(registry.session_auth("test-id").is_none());
    assert!(registry.owner_of("test-id").is_none());
    assert!(!Arc::ptr_eq(&original, &registry.session_lock("test-id")));
}

#[tokio::test(start_paused = true)]
async fn untracked_lock_lives_until_last_request_finishes() {
    let registry = registry();
    let lock = registry.session_lock("test-orphan");
    let first = registry.begin_request("test-orphan");
    let second = registry.begin_request("test-orphan");
    registry.finish(first, false);
    assert!(Arc::ptr_eq(&lock, &registry.session_lock("test-orphan")));
    registry.finish(second, false);
    assert!(!Arc::ptr_eq(&lock, &registry.session_lock("test-orphan")));
    assert!(registry.state.lock().unwrap().last_seen.is_empty());
}

#[tokio::test(start_paused = true)]
async fn purge_respects_boundary_busy_and_vanished_sessions() {
    let registry = registry();
    assert_eq!(IDLE_TIMEOUT, Duration::from_mins(30));
    let idle = live(&registry, "test-owner").await;
    let busy = live(&registry, "test-owner").await;
    let vanished = live(&registry, "test-owner").await;
    let active = registry.begin_request(&busy);
    assert!(registry.transport.terminate(&vanished));
    registry.purge_expired(Instant::now());
    assert!(registry.session_auth(&vanished).is_none());
    advance(Duration::from_secs(1799)).await;
    registry.purge_expired(Instant::now());
    assert!(registry.transport.has_session(&idle));
    advance(Duration::from_secs(1)).await;
    registry.purge_expired(Instant::now());
    assert!(!registry.transport.has_session(&idle));
    assert!(registry.session_auth(&idle).is_none());
    assert!(registry.transport.has_session(&busy));
    registry.finish(active, false);
    registry.purge_expired(Instant::now());
    assert!(registry.transport.has_session(&busy));
    advance(Duration::from_secs(1801)).await;
    registry.purge_expired(Instant::now());
    assert!(!registry.transport.has_session(&busy));
}

#[tokio::test(start_paused = true)]
async fn purge_clears_orphans_and_old_admin_marks() {
    let registry = registry();
    let start = Instant::now();
    registry.touch("test-orphan");
    let request = registry.begin_request("test-orphan");
    let _lock = registry.session_lock("test-orphan");
    registry
        .state
        .lock()
        .unwrap()
        .admin
        .insert("test-old".to_owned(), start);
    advance(IDLE_TIMEOUT).await;
    registry
        .state
        .lock()
        .unwrap()
        .admin
        .insert("test-new".to_owned(), Instant::now());
    registry.purge_expired(Instant::now());
    let state = registry.state.lock().unwrap();
    assert!(state.last_seen.is_empty() && state.locks.is_empty() && state.active.is_empty());
    assert!(!state.admin.contains_key("test-old"));
    assert!(state.admin.contains_key("test-new"));
    drop(state);
    registry.finish(request, true);
}

#[tokio::test(start_paused = true)]
async fn cap_evicts_oldest_idle_only_and_refuses_busy() {
    let registry = registry();
    assert_eq!(MAX_SESSIONS_PER_OWNER, 100);
    let other = live(&registry, "test-other").await;
    let oldest = live(&registry, "test-owner").await;
    let old_busy = registry.begin_request(&oldest);
    let victim = live(&registry, "test-owner").await;
    advance(Duration::from_secs(1)).await;
    let newer = populate(&registry, 98).await;
    let requests = newer.iter().map(|id| registry.begin_request(id)).collect();
    assert!(registry.enforce_owner_cap("test-owner"));
    assert!(!registry.transport.has_session(&victim));
    assert!(registry.transport.has_session(&other));
    assert!(registry.transport.has_session(&oldest));
    let newest = live(&registry, "test-owner").await;
    let new_busy = registry.begin_request(&newest);
    assert!(!registry.enforce_owner_cap("test-owner"));
    assert!(registry.enforce_owner_cap("test-other"));
    registry.finish(old_busy, false);
    registry.finish(new_busy, false);
    finish_requests(&registry, requests);
}

#[tokio::test(start_paused = true)]
async fn cap_ignores_dead_and_sorts_missing_stamp_first() {
    let registry = registry();
    let oldest = live(&registry, "test-owner").await;
    advance(Duration::from_secs(1)).await;
    let unstamped = live(&registry, "test-owner").await;
    registry
        .state
        .lock()
        .unwrap()
        .last_seen
        .shift_remove(&unstamped);
    let _newer = populate(&registry, 98).await;
    let mut guard = RequestGuard::default();
    registry.register("test-dead", registration("test-owner"), &mut guard);
    registry.finish(guard, false);
    assert!(registry.enforce_owner_cap("test-owner"));
    assert!(!registry.transport.has_session(&unstamped));
    assert!(registry.transport.has_session(&oldest));
    assert_eq!(registry.transport.live_session_ids().len(), 99);
    assert!(registry.enforce_owner_cap("test-owner"));
    assert_eq!(registry.transport.live_session_ids().len(), 99);
}

#[tokio::test(start_paused = true)]
async fn cleanup_runs_each_interval_and_can_be_cancelled() {
    let registry = Arc::new(registry());
    let first = live(&registry, "test-owner").await;
    let mut tasks = JoinSet::<()>::new();
    let owned = Arc::clone(&registry);
    tasks.spawn(async move {
        owned.run_cleanup().await;
    });
    yield_now().await;
    advance(Duration::from_secs(1799)).await;
    assert!(registry.transport.has_session(&first));
    advance(Duration::from_secs(1)).await;
    yield_now().await;
    assert!(!registry.transport.has_session(&first));
    let second = live(&registry, "test-owner").await;
    advance(IDLE_TIMEOUT).await;
    yield_now().await;
    assert!(!registry.transport.has_session(&second));
    tasks.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn cap_above_limit_evicts_until_room_exists() {
    let registry = registry();
    let oldest = live(&registry, "test-owner").await;
    advance(Duration::from_secs(1)).await;
    let second = live(&registry, "test-owner").await;
    advance(Duration::from_secs(1)).await;
    let _newer = populate(&registry, 99).await;
    assert!(registry.enforce_owner_cap("test-owner"));
    assert_eq!(registry.transport.live_session_ids().len(), 99);
    assert!(!registry.transport.has_session(&oldest));
    assert!(!registry.transport.has_session(&second));
    assert!(registry.owner_of(&oldest).is_none());
    assert!(registry.owner_of(&second).is_none());
}

#[tokio::test(start_paused = true)]
async fn registration_replaces_auth_and_client_metadata() {
    let registry = registry();
    let mut guard = RequestGuard::default();
    registry.register("test-id", registration("test-owner"), &mut guard);
    let mut next = registration("test-next");
    next.auth = SessionAuth::new(McpAuthFields::default());
    next.client_info = Some(ClientInfo {
        name: "test-first".to_owned(),
        version: "1".to_owned(),
    });
    registry.register("test-id", next, &mut guard);
    assert!(
        registry
            .session_auth("test-id")
            .unwrap()
            .snapshot()
            .client_ip
            .is_none()
    );
    let mut last = registration("test-last");
    last.client_info = Some(ClientInfo {
        name: "test-second".to_owned(),
        version: "2".to_owned(),
    });
    registry.register("test-id", last, &mut guard);
    assert_eq!(
        registry
            .state
            .lock()
            .unwrap()
            .clients
            .get("test-id")
            .unwrap()
            .name,
        "test-second"
    );
    registry.finish(guard, false);
}
