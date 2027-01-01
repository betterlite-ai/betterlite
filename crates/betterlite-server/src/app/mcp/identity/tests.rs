#![cfg(test)]

use super::McpIdentity;
use crate::app::mcp::core::McpCore;
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};
use betterlite_auth::admitted_user::UserReads as _;
use betterlite_mcp::oauth_identity_binding::{ActiveUserEmail as _, UserCredentialStore as _};
use betterlite_server_mcp::mcp::credential_write::JwtAdmission as _;
use std::sync::Arc;

#[tokio::test]
async fn config_only() {
    let state = state_for(&empty_config());
    let core = McpCore::build(&state.config, &state.shared);
    let identity = McpIdentity::build(&core, &state.config, &state.shared);
    let callers = identity.callers.unwrap();
    assert!(!callers.users.has_database());
    assert!(Arc::ptr_eq(
        &callers.writes.subjects.store.key_lookups,
        &callers.bridge.subjects.store.key_lookups
    ));
    assert_eq!(callers.active_user_email("unknown").await, None);
    assert!(
        identity
            .credentials
            .oauth_credential("u", "s")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn jwt_needs_database() {
    let mut config = empty_config();
    config.sections.auth_backend_dispatch.enable_jwt_auth.0 = true;
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let callers = mcp.identity.callers.as_ref().unwrap();
    assert!(!callers.bridge.jwt.enabled());
    assert!(!callers.writes.jwt.mapping_configured());
}
