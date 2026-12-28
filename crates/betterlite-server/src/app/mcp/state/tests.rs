#![cfg(test)]

use std::sync::Arc;

use axum::Router;

use super::McpState;
use crate::app::mcp::{mount, mount_public, start};
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn shared_returns_the_same_state_on_a_second_call() {
    let state = state_for(&empty_config());
    let first = McpState::shared(&state);
    let second = McpState::shared(&state);
    assert!(Arc::ptr_eq(&first, &second));
}

#[tokio::test]
async fn mount_mount_public_and_start_read_one_state() {
    let state = state_for(&empty_config());
    assert!(state.shared.mcp_area.get().is_none());
    drop(mount(Router::new(), &state));
    let mounted = Arc::clone(state.shared.mcp_area.get().unwrap());
    drop(mount_public(Router::new(), &state));
    start(&state).await;
    assert!(Arc::ptr_eq(&mounted, &McpState::shared(&state)));
}

#[tokio::test]
async fn mount_public_builds_the_state_on_its_own() {
    let state = state_for(&empty_config());
    drop(mount_public(Router::new(), &state));
    assert!(state.shared.mcp_area.get().is_some());
}

#[tokio::test]
async fn the_state_core_holds_the_shared_registry() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    assert!(Arc::ptr_eq(&mcp.core.registry, &state.shared.mcp_registry));
}
