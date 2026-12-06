#![cfg(test)]

use crate::routes::tests::{empty_config, state_for};

use super::build;

#[tokio::test]
async fn build_installs_local_invalidation() {
    let state = state_for(&empty_config());
    let engine = build(&state);
    assert!(engine.invalidation.is_some());
}
