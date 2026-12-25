#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::admitted_user::TeamLimits as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::registry::resolution::ServerAccessCheck as _;
use betterlite_server_mcp::mcp::management_server_access::AccessibleServerSources as _;

use super::McpIdentity;
use super::access::human::ServerTeamLimits;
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
    assert!(Arc::ptr_eq(
        &identity.server_access.access,
        &identity.access
    ));
    assert!(Arc::ptr_eq(&identity.accessible.access, &identity.access));
}

// without a database the empty registry grants nothing, a plain key is its own one context and no team sets limits
#[tokio::test]
async fn the_access_ports_answer_without_a_database() {
    let config = empty_config();
    let state = state_for(&config);
    let core = McpCore::build(&config, &state.shared);
    let identity = McpIdentity::build(&core, &state);
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    assert!(
        !identity
            .server_access
            .can_access(&auth, "missing")
            .await
            .unwrap()
    );
    let tables = identity.accessible.allowed_server_tables(&auth).await;
    assert!(tables.unwrap().is_empty());
    let contexts = identity.accessible.effective_auth_contexts(&auth).await;
    assert_eq!(contexts.unwrap().len(), 1);
    let limits = ServerTeamLimits {
        access: Arc::clone(&identity.access),
    };
    assert!(limits.team_rpm_limits(&auth).await.is_none());
}
