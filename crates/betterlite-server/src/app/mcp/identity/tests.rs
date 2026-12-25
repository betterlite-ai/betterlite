#![cfg(test)]

use std::sync::Arc;

use super::McpIdentity;
use crate::app::mcp::core::McpCore;
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn identity_builds_from_a_core_made_from_config_only() {
    let config = empty_config();
    let state = state_for(&config);
    let core = McpCore::build(&config, &state.shared);
    let identity = McpIdentity::build(&core, &state);
    assert!(state.shared.db.is_none());
    assert!(identity.credentials.table.is_none());
    assert!(identity.subjects.store.database.is_none());
    assert_eq!(identity.settings.subjects.admin_name, "default_user_id");
    assert_eq!(identity.subjects.settings.admin_name, "default_user_id");
}

#[tokio::test]
async fn the_identity_reads_the_server_it_was_built_from() {
    let config = empty_config();
    let state = state_for(&config);
    let core = McpCore::build(&config, &state.shared);
    let identity = McpIdentity::build(&core, &state);
    let held = identity.subjects.store.state.upgrade().unwrap();
    assert!(Arc::ptr_eq(&held, &state));
    assert!(Arc::ptr_eq(&identity.emails.subjects, &identity.subjects));
    let keyed = identity.keys.state.upgrade().unwrap();
    assert!(Arc::ptr_eq(&keyed, &state));
}
