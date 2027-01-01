#![cfg(test)]

use std::sync::Arc;

use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn stores_are_shared_inside_one_gateway_only() {
    let state = state_for(&empty_config());
    let first = McpState::shared(&state);
    let second = McpState::shared(&state);
    let other = McpState::shared(&state_for(&empty_config()));
    assert!(Arc::ptr_eq(&first.tokens.resolver, &second.tokens.resolver));
    assert!(!Arc::ptr_eq(&first.tokens.caches, &other.tokens.caches));
    assert!(Arc::ptr_eq(
        &first.tokens.binding.jwks,
        &first.identity.jwks
    ));
    assert!(Arc::ptr_eq(
        &first.tokens.assertions.access.cache,
        &first.core.sso_assertions
    ));
}
