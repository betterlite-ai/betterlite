#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::Mutex;

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::admitted_user::with_session_resource_server_id;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::source_auth::fixtures::admitted_subject;
use betterlite_auth::source_auth::{scoped_source_auth, source_identity};
use betterlite_db::budget_permission_rows::{LiteLLMObjectPermissionTable, PermissionList};
use rstest::rstest;

use super::{ActingUsers, GrantedToolsets, ToolsetPermissions, ToolsetScope, ToolsetScopeError};
use crate::rest_access::error::{RestAccessError, RestDetail};

fn auth(fields: &str) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap())).unwrap()
}

fn user_id(auth: &UserAPIKeyAuth) -> String {
    key_identity(auth).user_id.unwrap_or("").to_owned()
}

#[derive(serde::Deserialize)]
struct SerializedAuth {
    object_permission: Option<LiteLLMObjectPermissionTable>,
}

fn permission_row(auth: &UserAPIKeyAuth) -> LiteLLMObjectPermissionTable {
    let text = serde_json::to_string(auth).unwrap();
    serde_json::from_str::<SerializedAuth>(&text)
        .unwrap()
        .object_permission
        .unwrap()
}

struct FakeActingUsers {
    acting: UserAPIKeyAuth,
    fault: bool,
    calls: Mutex<Vec<String>>,
}

impl FakeActingUsers {
    fn returning(acting: UserAPIKeyAuth) -> Self {
        Self {
            acting,
            fault: false,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn failing() -> Self {
        Self {
            acting: auth(r#"{"user_id":"test-unused"}"#),
            fault: true,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl ActingUsers for FakeActingUsers {
    fn acting_user_auth(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, ToolsetScopeError>> + Send {
        self.calls.lock().unwrap().push(user_id(auth));
        if self.fault {
            ready(Err(ToolsetScopeError::Port("test-acting-port".to_owned())))
        } else {
            ready(Ok(self.acting.clone()))
        }
    }
}

struct FakeGrantedToolsets {
    grants: BTreeSet<String>,
    calls: Mutex<Vec<String>>,
}

impl FakeGrantedToolsets {
    fn granting(ids: &[&str]) -> Self {
        Self {
            grants: ids.iter().map(|id| String::from(*id)).collect(),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl GrantedToolsets for FakeGrantedToolsets {
    fn granted_toolset_ids(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = BTreeSet<String>> + Send {
        self.calls.lock().unwrap().push(user_id(auth));
        ready(self.grants.clone())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PermissionCall {
    ids: Vec<String>,
    fresh: bool,
}

struct FakeToolsetPermissions {
    permissions: BTreeMap<String, Vec<String>>,
    fault: bool,
    calls: Mutex<Vec<PermissionCall>>,
}

impl FakeToolsetPermissions {
    fn returning(permissions: BTreeMap<String, Vec<String>>) -> Self {
        Self {
            permissions,
            fault: false,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn failing() -> Self {
        Self {
            permissions: BTreeMap::new(),
            fault: true,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<PermissionCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl ToolsetPermissions for FakeToolsetPermissions {
    fn toolset_permissions(
        &self,
        toolset_ids: &[String],
        requires_fresh_policy: bool,
    ) -> impl Future<Output = Result<BTreeMap<String, Vec<String>>, ToolsetScopeError>> + Send {
        self.calls.lock().unwrap().push(PermissionCall {
            ids: toolset_ids.to_vec(),
            fresh: requires_fresh_policy,
        });
        if self.fault {
            ready(Err(ToolsetScopeError::Port(
                "test-permissions-port".to_owned(),
            )))
        } else {
            ready(Ok(self.permissions.clone()))
        }
    }
}

fn two_servers() -> BTreeMap<String, Vec<String>> {
    BTreeMap::from([
        ("test-server-a".to_owned(), vec!["test-tool-1".to_owned()]),
        ("test-server-b".to_owned(), Vec::new()),
    ])
}

fn toolset_call() -> PermissionCall {
    PermissionCall {
        ids: vec!["test-toolset".to_owned()],
        fresh: false,
    }
}

fn no_mcp_auth(role: &str) -> UserAPIKeyAuth {
    auth(&format!(
        r#"{{"user_id":"test-key","user_role":"{role}","object_permission":{{"object_permission_id":"test-row","mcp_servers":["no-mcp-servers"]}}}}"#
    ))
}

#[rstest]
#[case::admin("proxy_admin")]
#[case::plain_key("customer")]
#[tokio::test]
async fn refusal_no_mcp_servers_denies_before_acting(#[case] role: &str) {
    let input = no_mcp_auth(role);
    let acting = FakeActingUsers::returning(auth(r#"{"user_id":"test-acting"}"#));
    let granted = FakeGrantedToolsets::granting(&["test-toolset"]);
    let permissions = FakeToolsetPermissions::returning(BTreeMap::new());
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let error = scope
        .apply_toolset_scope(&input, "test-toolset")
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ToolsetScopeError::Forbidden(
            "API key is scoped to no MCP servers; toolset access is denied.".to_owned()
        )
    );
    assert!(scope.acting.calls().is_empty());
    assert!(scope.granted.calls().is_empty());
    assert!(scope.permissions.calls().is_empty());
}

#[tokio::test]
async fn refusal_non_admin_without_the_toolset_grant_is_denied() {
    let input = auth(r#"{"user_id":"test-key"}"#);
    let acting = FakeActingUsers::returning(auth(r#"{"user_id":"test-acting"}"#));
    let granted = FakeGrantedToolsets::granting(&["test-other-toolset"]);
    let permissions = FakeToolsetPermissions::returning(BTreeMap::new());
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let error = scope
        .apply_toolset_scope(&input, "test-toolset")
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ToolsetScopeError::Forbidden(
            "API key does not have access to toolset 'test-toolset'.".to_owned()
        )
    );
    assert_eq!(scope.acting.calls(), vec!["test-acting".to_owned()]);
    assert_eq!(scope.granted.calls(), vec!["test-acting".to_owned()]);
    assert!(scope.permissions.calls().is_empty());
}

#[tokio::test]
async fn refusal_admin_passes_without_reading_grants() {
    let input = auth(r#"{"user_id":"test-key"}"#);
    let acting = FakeActingUsers::returning(auth(
        r#"{"user_id":"test-admin","user_role":"proxy_admin"}"#,
    ));
    let granted = FakeGrantedToolsets::granting(&[]);
    let permissions = FakeToolsetPermissions::returning(two_servers());
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let result = scope
        .apply_toolset_scope(&input, "test-toolset")
        .await
        .unwrap();
    assert!(scope.granted.calls().is_empty());
    let pinned = source_identity(&result).mcp_toolset_id;
    assert_eq!(pinned, Some("test-toolset"));
    let row = permission_row(&result);
    assert_eq!(row.object_permission_id, "toolset-scope");
    assert_eq!(
        row.mcp_servers,
        PermissionList(Some(vec![
            "test-server-a".to_owned(),
            "test-server-b".to_owned()
        ]))
    );
}

#[tokio::test]
async fn refusal_admitted_session_server_outside_the_toolset_is_denied() {
    let input = auth(r#"{"user_id":"test-session"}"#);
    let admitted = with_session_resource_server_id(
        admitted_subject(BTreeMap::new(), None, true).unwrap(),
        Some("test-other-server".to_owned()),
    );
    let acting = FakeActingUsers::returning(admitted);
    let granted = FakeGrantedToolsets::granting(&["test-toolset"]);
    let permissions = FakeToolsetPermissions::returning(two_servers());
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let error = scope
        .apply_toolset_scope(&input, "test-toolset")
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ToolsetScopeError::Forbidden(
            "API key does not have access to toolset 'test-toolset'.".to_owned()
        )
    );
    assert_eq!(scope.granted.calls().len(), 1);
    assert_eq!(
        scope.permissions.calls(),
        vec![PermissionCall {
            ids: vec!["test-toolset".to_owned()],
            fresh: true
        }]
    );
}

#[tokio::test]
async fn scoped_key_gets_the_rewritten_row_and_the_pin() {
    let input = auth(r#"{"user_id":"test-key"}"#);
    let acting = FakeActingUsers::returning(auth(
        r#"{"user_id":"test-acting","object_permission":{"object_permission_id":"test-existing","mcp_servers":["test-old-server"],"mcp_access_groups":["test-group"],"mcp_toolsets":["test-old-toolset"],"models":["test-model"]}}"#,
    ));
    let granted = FakeGrantedToolsets::granting(&["test-toolset"]);
    let permissions = FakeToolsetPermissions::returning(two_servers());
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let result = scope
        .apply_toolset_scope(&input, "test-toolset")
        .await
        .unwrap();
    assert_eq!(source_identity(&result).user_id, Some("test-acting"));
    let pinned = source_identity(&result).mcp_toolset_id;
    assert_eq!(pinned, Some("test-toolset"));
    let row = permission_row(&result);
    assert_eq!(row.object_permission_id, "test-existing");
    assert_eq!(
        row.mcp_servers,
        PermissionList(Some(vec![
            "test-server-a".to_owned(),
            "test-server-b".to_owned()
        ]))
    );
    assert_eq!(row.mcp_tool_permissions, Some(two_servers()));
    assert_eq!(row.mcp_toolsets, Some(Vec::new()));
    let expected_groups = PermissionList(Some(vec!["test-group".to_owned()]));
    assert_eq!(row.mcp_access_groups, expected_groups);
    let expected_models = PermissionList(Some(vec!["test-model".to_owned()]));
    assert_eq!(row.models, expected_models);
    assert_eq!(scope.granted.calls(), vec!["test-acting".to_owned()]);
    assert_eq!(scope.permissions.calls(), vec![toolset_call()]);
}

#[tokio::test]
async fn scoped_key_without_a_row_gets_the_toolset_scope_row() {
    let input = auth(r#"{"user_id":"test-key"}"#);
    let acting = FakeActingUsers::returning(auth(r#"{"user_id":"test-acting"}"#));
    let granted = FakeGrantedToolsets::granting(&["test-toolset"]);
    let permissions = FakeToolsetPermissions::returning(two_servers());
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let result = scope
        .apply_toolset_scope(&input, "test-toolset")
        .await
        .unwrap();
    let pinned = source_identity(&result).mcp_toolset_id;
    assert_eq!(pinned, Some("test-toolset"));
    let row = permission_row(&result);
    assert_eq!(row.object_permission_id, "toolset-scope");
    assert_eq!(
        row.mcp_servers,
        PermissionList(Some(vec![
            "test-server-a".to_owned(),
            "test-server-b".to_owned()
        ]))
    );
    assert_eq!(row.mcp_tool_permissions, Some(two_servers()));
    assert_eq!(row.mcp_toolsets, None);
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

#[tokio::test]
async fn scoped_key_with_an_empty_permission_map_grants_nothing() {
    let input = auth(r#"{"user_id":"test-key"}"#);
    let acting = FakeActingUsers::returning(auth(
        r#"{"user_id":"test-acting","object_permission":{"object_permission_id":"test-existing","mcp_servers":["test-old-server"],"mcp_tool_permissions":{"test-old-server":["test-old-tool"]}}}"#,
    ));
    let granted = FakeGrantedToolsets::granting(&["test-toolset"]);
    let permissions = FakeToolsetPermissions::returning(BTreeMap::new());
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let result = scope
        .apply_toolset_scope(&input, "test-toolset")
        .await
        .unwrap();
    let row = permission_row(&result);
    assert_eq!(row.mcp_servers, PermissionList(Some(Vec::new())));
    assert_eq!(row.mcp_tool_permissions, Some(BTreeMap::new()));
}

#[tokio::test]
async fn scoped_permissions_are_read_without_the_fresh_flag() {
    let input = auth(r#"{"user_id":"test-key"}"#);
    let fresh_key = scoped_source_auth(
        &admitted_subject(BTreeMap::new(), None, true).unwrap(),
        Some("test-team"),
        None,
        true,
    );
    assert!(source_identity(&fresh_key).requires_fresh_policy);
    assert!(!key_identity(&fresh_key).mcp_admitted_user_subject);
    let acting = FakeActingUsers::returning(fresh_key);
    let granted = FakeGrantedToolsets::granting(&["test-toolset"]);
    let permissions = FakeToolsetPermissions::returning(two_servers());
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let result = scope
        .apply_toolset_scope(&input, "test-toolset")
        .await
        .unwrap();
    assert_eq!(
        source_identity(&result).mcp_toolset_id,
        Some("test-toolset")
    );
    assert_eq!(scope.permissions.calls(), vec![toolset_call()]);
}

#[tokio::test]
async fn admitted_user_is_pinned_without_rewriting_the_permission() {
    let input = auth(r#"{"user_id":"test-session"}"#);
    let fields = serde_json::from_str(
        r#"{"user_id":"test-user","object_permission":{"object_permission_id":"test-own","mcp_servers":["test-server"]}}"#,
    )
    .unwrap();
    let subject = admitted_subject(fields, None, true).unwrap();
    let admitted = with_session_resource_server_id(subject, Some("test-server-a".to_owned()));
    let serialized_before = serde_json::to_string(&admitted).unwrap();
    let acting = FakeActingUsers::returning(admitted);
    let granted = FakeGrantedToolsets::granting(&["test-toolset"]);
    let permissions = FakeToolsetPermissions::returning(two_servers());
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let result = scope
        .apply_toolset_scope(&input, "test-toolset")
        .await
        .unwrap();
    assert_eq!(
        source_identity(&result).mcp_toolset_id,
        Some("test-toolset")
    );
    assert!(key_identity(&result).mcp_admitted_user_subject);
    assert_eq!(serde_json::to_string(&result).unwrap(), serialized_before);
    assert_eq!(
        scope.permissions.calls(),
        vec![PermissionCall {
            ids: vec!["test-toolset".to_owned()],
            fresh: true
        }]
    );
}

#[tokio::test]
async fn admitted_user_without_a_session_resource_server_is_pinned_unchecked() {
    let input = auth(r#"{"user_id":"test-session"}"#);
    let admitted = admitted_subject(BTreeMap::new(), None, true).unwrap();
    let acting = FakeActingUsers::returning(admitted);
    let granted = FakeGrantedToolsets::granting(&["test-toolset"]);
    let permissions = FakeToolsetPermissions::returning(two_servers());
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let result = scope
        .apply_toolset_scope(&input, "test-toolset")
        .await
        .unwrap();
    assert_eq!(
        source_identity(&result).mcp_toolset_id,
        Some("test-toolset")
    );
    assert!(scope.permissions.calls().is_empty());
}

#[tokio::test]
async fn server_ids_returns_the_keys_without_the_fresh_flag() {
    let acting = FakeActingUsers::returning(auth(r#"{"user_id":"test-acting"}"#));
    let granted = FakeGrantedToolsets::granting(&[]);
    let permissions = FakeToolsetPermissions::returning(two_servers());
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let ids = scope.toolset_server_ids("test-toolset").await.unwrap();
    assert_eq!(
        ids,
        BTreeSet::from(["test-server-a".to_owned(), "test-server-b".to_owned()])
    );
    assert_eq!(scope.permissions.calls(), vec![toolset_call()]);
    assert!(scope.acting.calls().is_empty());
    assert!(scope.granted.calls().is_empty());
}

#[tokio::test]
async fn error_acting_port_failure_is_returned() {
    let input = auth(r#"{"user_id":"test-key"}"#);
    let acting = FakeActingUsers::failing();
    let granted = FakeGrantedToolsets::granting(&["test-toolset"]);
    let permissions = FakeToolsetPermissions::returning(two_servers());
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let error = scope
        .apply_toolset_scope(&input, "test-toolset")
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ToolsetScopeError::Port("test-acting-port".to_owned())
    );
}

#[tokio::test]
async fn error_permissions_port_failure_is_returned() {
    let input = auth(r#"{"user_id":"test-key"}"#);
    let acting = FakeActingUsers::returning(auth(r#"{"user_id":"test-acting"}"#));
    let granted = FakeGrantedToolsets::granting(&["test-toolset"]);
    let permissions = FakeToolsetPermissions::failing();
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let error = scope
        .apply_toolset_scope(&input, "test-toolset")
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ToolsetScopeError::Port("test-permissions-port".to_owned())
    );
}

#[tokio::test]
async fn error_admitted_permissions_failure_is_returned() {
    let input = auth(r#"{"user_id":"test-session"}"#);
    let admitted = with_session_resource_server_id(
        admitted_subject(BTreeMap::new(), None, false).unwrap(),
        Some("test-server-a".to_owned()),
    );
    let acting = FakeActingUsers::returning(admitted);
    let granted = FakeGrantedToolsets::granting(&["test-toolset"]);
    let permissions = FakeToolsetPermissions::failing();
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let error = scope
        .apply_toolset_scope(&input, "test-toolset")
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ToolsetScopeError::Port("test-permissions-port".to_owned())
    );
}

#[tokio::test]
async fn error_server_ids_permissions_failure_is_returned() {
    let acting = FakeActingUsers::returning(auth(r#"{"user_id":"test-acting"}"#));
    let granted = FakeGrantedToolsets::granting(&[]);
    let permissions = FakeToolsetPermissions::failing();
    let scope = ToolsetScope {
        acting,
        granted,
        permissions,
    };
    let error = scope.toolset_server_ids("test-toolset").await.unwrap_err();
    assert_eq!(
        error,
        ToolsetScopeError::Port("test-permissions-port".to_owned())
    );
}

#[test]
fn error_forbidden_converts_to_a_text_403() {
    let converted = RestAccessError::from(ToolsetScopeError::Forbidden("test-detail".to_owned()));
    assert_eq!(
        converted,
        RestAccessError::Http {
            status: 403,
            detail: RestDetail::Text("test-detail".to_owned())
        }
    );
}

#[test]
fn error_port_converts_to_a_port_error() {
    let converted = RestAccessError::from(ToolsetScopeError::Port("test-port".to_owned()));
    assert_eq!(converted, RestAccessError::Port("test-port".to_owned()));
}
