#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::PermissionList;
use rstest::rstest;

use super::{pin_toolset, scope_to_toolset, toolset_view};
use crate::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

fn auth(fields: &str) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap())).unwrap()
}

#[rstest]
#[case::listed_among_others(
    r#"{"object_permission":{"object_permission_id":"test-row","mcp_servers":["test-other","no-mcp-servers"]}}"#,
    true
)]
#[case::listed_alone(
    r#"{"object_permission":{"object_permission_id":"test-row","mcp_servers":["no-mcp-servers"]}}"#,
    true
)]
#[case::other_servers_only(
    r#"{"object_permission":{"object_permission_id":"test-row","mcp_servers":["test-other"]}}"#,
    false
)]
#[case::servers_unset(
    r#"{"object_permission":{"object_permission_id":"test-row","mcp_servers":null}}"#,
    false
)]
#[case::servers_empty(
    r#"{"object_permission":{"object_permission_id":"test-row","mcp_servers":[]}}"#,
    false
)]
fn view_reports_the_no_mcp_servers_opt_out(#[case] fields: &str, #[case] expected: bool) {
    assert_eq!(toolset_view(&auth(fields)).opts_out_of_mcp.0, expected);
}

#[test]
fn view_without_an_object_permission_does_not_opt_out() {
    assert!(
        !toolset_view(&auth(r#"{"user_id":"test-user"}"#))
            .opts_out_of_mcp
            .0
    );
}

#[test]
fn view_reads_only_the_tokens_own_object_permission() {
    let auth = auth(
        r#"{"user_id":"test-user","team_object_permission":{"object_permission_id":"test-team","mcp_servers":["no-mcp-servers"]},"end_user_object_permission":{"object_permission_id":"test-end-user","mcp_servers":["no-mcp-servers"]}}"#,
    );
    assert!(!toolset_view(&auth).opts_out_of_mcp.0);
}

#[rstest]
#[case::proxy_admin(r#"{"user_role":"proxy_admin"}"#, true)]
#[case::proxy_admin_viewer(r#"{"user_role":"proxy_admin_viewer"}"#, true)]
#[case::org_admin(r#"{"user_role":"org_admin"}"#, false)]
#[case::internal_user(r#"{"user_role":"internal_user"}"#, false)]
#[case::internal_user_viewer(r#"{"user_role":"internal_user_viewer"}"#, false)]
#[case::team(r#"{"user_role":"team"}"#, false)]
#[case::customer(r#"{"user_role":"customer"}"#, false)]
#[case::no_role(r#"{"user_role":null}"#, false)]
#[case::no_role_field(r#"{"user_id":"test-user"}"#, false)]
fn view_reports_the_admin_view(#[case] fields: &str, #[case] expected: bool) {
    assert_eq!(toolset_view(&auth(fields)).has_admin_view.0, expected);
}

#[test]
fn view_reports_the_admitted_subject_marker() {
    let mut auth = auth(r#"{"user_id":"test-user"}"#);
    assert!(!toolset_view(&auth).admitted_subject.0);
    auth.extra.mcp_access.mcp_admitted_user_subject = true;
    assert!(toolset_view(&auth).admitted_subject.0);
}

#[test]
fn view_reports_the_fresh_policy_flag() {
    let mut auth = auth(r#"{"user_id":"test-user"}"#);
    assert!(!toolset_view(&auth).requires_fresh_policy.0);
    auth.extra.requires_fresh_policy = true;
    assert!(toolset_view(&auth).requires_fresh_policy.0);
}

#[test]
fn view_reports_the_session_resource_server_id() {
    let mut auth = auth(r#"{"user_id":"test-user"}"#);
    assert_eq!(toolset_view(&auth).session_resource_server_id, None);
    auth.extra.mcp_session_resource_server_id = Some("test-resource".to_owned());
    assert_eq!(
        toolset_view(&auth).session_resource_server_id,
        Some("test-resource")
    );
}

#[test]
fn rewrite_existing_row_keeps_its_id_access_groups_and_other_fields() {
    let auth = auth(
        r#"{"user_id":"test-user","object_permission_id":"test-row-id","object_permission":{"object_permission_id":"test-row-id","mcp_servers":["test-old-server"],"mcp_access_groups":["test-group"],"mcp_toolsets":["test-old-toolset"],"models":["test-model"]}}"#,
    );
    let tool_permissions = BTreeMap::from([
        ("test-server-a".to_owned(), vec!["test-tool-1".to_owned()]),
        ("test-server-b".to_owned(), Vec::new()),
    ]);
    let scoped = scope_to_toolset(&auth, "test-toolset", &tool_permissions);
    let row = scoped.view.token.object_permission.as_ref().unwrap();
    assert_eq!(row.object_permission_id, "test-row-id");
    assert_eq!(
        row.mcp_servers,
        PermissionList(Some(vec![
            "test-server-a".to_owned(),
            "test-server-b".to_owned()
        ]))
    );
    assert_eq!(row.mcp_toolsets, Some(Vec::new()));
    assert_eq!(row.mcp_tool_permissions, Some(tool_permissions));
    assert_eq!(
        row.mcp_access_groups,
        PermissionList(Some(vec!["test-group".to_owned()]))
    );
    assert_eq!(
        row.models,
        PermissionList(Some(vec!["test-model".to_owned()]))
    );
    assert_eq!(scoped.extra.mcp_toolset_id.as_deref(), Some("test-toolset"));
    assert_eq!(
        scoped.view.token.object_permission_id.as_deref(),
        Some("test-row-id")
    );
}

#[test]
fn rewrite_changes_only_the_object_permission_and_the_toolset_id() {
    let auth = auth(
        r#"{"user_id":"test-user","team_id":"test-team","object_permission":{"object_permission_id":"test-row","mcp_servers":["test-old-server"]}}"#,
    );
    let scoped = scope_to_toolset(&auth, "test-toolset", &BTreeMap::new());
    let mut otherwise_unchanged = auth;
    otherwise_unchanged.view.token.object_permission = scoped.view.token.object_permission.clone();
    assert_eq!(
        serde_json::to_string(&scoped).unwrap(),
        serde_json::to_string(&otherwise_unchanged).unwrap()
    );
    assert_eq!(scoped.extra.mcp_toolset_id.as_deref(), Some("test-toolset"));
}

#[test]
fn rewrite_without_a_row_builds_the_toolset_scope_row() {
    let auth = auth(r#"{"user_id":"test-user"}"#);
    let tool_permissions =
        BTreeMap::from([("test-server".to_owned(), vec!["test-tool".to_owned()])]);
    let scoped = scope_to_toolset(&auth, "test-toolset", &tool_permissions);
    let row = scoped.view.token.object_permission.as_ref().unwrap();
    assert_eq!(row.object_permission_id, "toolset-scope");
    assert_eq!(
        row.mcp_servers,
        PermissionList(Some(vec!["test-server".to_owned()]))
    );
    assert_eq!(row.mcp_tool_permissions, Some(tool_permissions));
    assert_eq!(row.mcp_toolsets, None);
    assert_eq!(scoped.extra.mcp_toolset_id.as_deref(), Some("test-toolset"));
    assert_eq!(scoped.view.token.object_permission_id, None);
}

#[test]
fn rewrite_without_a_row_leaves_every_other_list_unset() {
    let auth = auth(r#"{"user_id":"test-user"}"#);
    let scoped = scope_to_toolset(&auth, "test-toolset", &BTreeMap::new());
    let row = scoped.view.token.object_permission.as_ref().unwrap();
    assert_eq!(row.mcp_access_groups, PermissionList(None));
    assert_eq!(row.vector_stores, PermissionList(None));
    assert_eq!(row.agents, PermissionList(None));
    assert_eq!(row.agent_access_groups, PermissionList(None));
    assert_eq!(row.models, PermissionList(None));
    assert_eq!(row.blocked_tools, PermissionList(None));
    assert_eq!(row.search_tools, PermissionList(None));
    assert_eq!(row.mcp_tool_search_enabled, None);
    assert_eq!(row.skills, None);
}

#[test]
fn rewrite_with_no_permissions_grants_nothing() {
    let auth = auth(
        r#"{"object_permission":{"object_permission_id":"test-row","mcp_servers":["test-old-server"],"mcp_tool_permissions":{"test-old-server":["test-old-tool"]}}}"#,
    );
    let scoped = scope_to_toolset(&auth, "test-empty-toolset", &BTreeMap::new());
    let row = scoped.view.token.object_permission.as_ref().unwrap();
    assert_eq!(row.mcp_servers, PermissionList(Some(Vec::new())));
    assert_eq!(row.mcp_tool_permissions, Some(BTreeMap::new()));
    assert_eq!(row.mcp_toolsets, Some(Vec::new()));
}

#[test]
fn pin_changes_only_the_toolset_id() {
    let mut auth = auth(
        r#"{"user_id":"test-user","team_id":"test-team","user_role":"proxy_admin","object_permission":{"object_permission_id":"test-row","mcp_servers":["test-server"]}}"#,
    );
    auth.extra.requires_fresh_policy = true;
    auth.extra.mcp_access.mcp_admitted_user_subject = true;
    auth.extra.mcp_session_resource_server_id = Some("test-resource".to_owned());
    let pinned = pin_toolset(&auth, "test-toolset");
    assert_eq!(pinned.extra.mcp_toolset_id.as_deref(), Some("test-toolset"));
    assert_eq!(
        serde_json::to_string(&pinned).unwrap(),
        serde_json::to_string(&auth).unwrap()
    );
    assert_eq!(
        pinned.extra.requires_fresh_policy,
        auth.extra.requires_fresh_policy
    );
    assert_eq!(
        pinned.extra.mcp_access.mcp_admitted_user_subject,
        auth.extra.mcp_access.mcp_admitted_user_subject
    );
    assert_eq!(
        pinned.extra.mcp_session_resource_server_id,
        auth.extra.mcp_session_resource_server_id
    );
}
