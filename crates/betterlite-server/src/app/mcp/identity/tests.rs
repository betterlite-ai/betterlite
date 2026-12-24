#![cfg(test)]

use super::McpIdentity;
use crate::app::mcp::core::McpCore;
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn identity_builds_from_a_core_made_from_config_only() {
    let config = empty_config();
    let state = state_for(&config);
    let core = McpCore::build(&config, &state.shared);
    let identity = McpIdentity::build(&core, &config, &state.shared);
    assert!(state.shared.db.is_none());
    assert!(identity.credentials.table.is_none());
    assert_eq!(identity.settings.subjects.admin_name, "default_user_id");
}
