#![cfg(test)]
pub(super) mod support;
use super::open::OpenChannels as _;
use crate::access::{AccessScope, ServerAccess};
use betterlite_auth::admitted_user::with_session_resource_server_id;
use betterlite_auth::master_key_admin::master_key_admin_auth;
use betterlite_auth::request_quota_view::{RequestQuotaViewExt as _, ServerOnlyFields};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::with_explicit_grants_only;
use betterlite_models::key_digest::hashing::hash_token;
use rstest::rstest;
use secrecy::SecretString;
use support::{auth, registry, strings, subject, union};

#[rstest]
#[case::absent(None, true)]
#[case::empty(Some("{}"), true)]
#[case::empty_user(Some(r#"{"user_id":""}"#), false)]
#[case::user(Some(r#"{"user_id":"test-user"}"#), false)]
#[case::role(Some(r#"{"user_role":"internal_user"}"#), false)]
#[case::key(Some(r#"{"api_key":"test-key"}"#), false)]
#[tokio::test]
async fn anonymous_passthrough(#[case] json: Option<&str>, #[case] anonymous: bool) {
    let registry = registry();
    let resolver = union(&registry);
    let caller = json.map(auth);
    let result = resolver
        .allowed_servers(caller.as_ref(), None)
        .await
        .unwrap();
    assert_eq!(result.contains(&"test-pass".to_owned()), anonymous);
    assert!(result.contains(&"test-open".to_owned()));
    assert!(result.contains(&"test-grant".to_owned()));
}

#[tokio::test]
async fn ordered_union_and_tables() {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.grants.access.server_ids =
        strings(&["test-closed", "test-grant", "test-grant", "test-unknown"]);
    let caller = auth(r#"{"user_id":"test-user"}"#);
    let ids = resolver.allowed_servers(Some(&caller), None).await.unwrap();
    assert_eq!(
        ids,
        strings(&[
            "test-grant",
            "test-closed",
            "test-unknown",
            "test-open",
            "test-own"
        ])
    );
    let tables = resolver.allowed_tables(Some(&caller)).await.unwrap();
    assert_eq!(
        tables
            .iter()
            .map(|row| row.server_id.as_str())
            .collect::<Vec<_>>(),
        ["test-grant", "test-closed", "test-open", "test-own"]
    );
    assert_eq!(
        serde_json::to_string(tables.first().unwrap()).unwrap(),
        serde_json::to_string(
            &registry.server_table(registry.server_by_id("test-grant", None).unwrap())
        )
        .unwrap()
    );
}

use crate::registry::lookup::ServerLookups as _;
use crate::registry::table::ServerTables as _;

#[rstest]
#[case::opt_out(r#"{"user_id":"test-user","object_permission":{"object_permission_id":"test-p","mcp_servers":["no-mcp-servers"]}}"#, &[])]
#[case::empty(r#"{"user_id":"test-user","object_permission":{"object_permission_id":"test-p","mcp_servers":[]}}"#, &["test-grant", "test-open", "test-own"])]
#[tokio::test]
async fn explicit_permission(#[case] json: &str, #[case] expected: &[&str]) {
    let registry = registry();
    let resolver = union(&registry);
    let caller = auth(json);
    assert_eq!(
        resolver.allowed_servers(Some(&caller), None).await.unwrap(),
        strings(expected)
    );
    assert!(resolver.reads.calls.lock().unwrap().is_empty());
    if expected.is_empty() {
        assert!(resolver.grants.calls.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn explicit_permission_fallback_skips_submitted() {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.grants.fault = Some("access");
    let caller = auth(
        r#"{"user_id":"test-user","object_permission":{"object_permission_id":"test-p","mcp_servers":[]}}"#,
    );
    assert_eq!(
        resolver.allowed_servers(Some(&caller), None).await.unwrap(),
        strings(&["test-open", "test-own"])
    );
    assert!(resolver.reads.calls.lock().unwrap().is_empty());
    assert!(resolver.cache.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::normal(None, false)]
#[case::admin(None, true)]
#[case::fallback(Some("access"), false)]
#[case::admin_fault(Some("admin"), false)]
#[tokio::test]
async fn session_ceiling(#[case] fault: Option<&'static str>, #[case] admin: bool) {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.grants.fault = fault;
    resolver.grants.admin = admin;
    let caller = with_session_resource_server_id(
        subject(
            r#"{"user_id":"test-user","object_permission":{"object_permission_id":"test-p","mcp_servers":[]}}"#,
        ),
        Some("test-own".to_owned()),
    );
    assert_eq!(resolver.session_scope(Some(&caller)), Some("test-own"));
    assert_eq!(
        resolver.allowed_servers(Some(&caller), None).await.unwrap(),
        strings(&["test-own"])
    );
    let absent = with_session_resource_server_id(caller, Some("test-missing".to_owned()));
    let missing_resource = resolver.allowed_servers(Some(&absent), None).await.unwrap();
    assert!(missing_resource.is_empty());
    let key = with_session_resource_server_id(auth("{}"), Some("test-own".to_owned()));
    assert_eq!(resolver.session_scope(Some(&key)), None);
    assert_eq!(resolver.session_scope(None), None);
    assert_eq!(resolver.session_scope(Some(&subject("{}"))), None);
}

#[rstest]
#[case::access("access")]
#[case::admin("admin")]
#[tokio::test]
async fn fallback_and_explicit_only(#[case] fault: &'static str) {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.grants.fault = Some(fault);
    let caller = auth(r#"{"user_id":"test-user"}"#);
    assert_eq!(
        resolver.allowed_servers(Some(&caller), None).await.unwrap(),
        strings(&["test-open", "test-own", "test-closed"])
    );
    let explicit = with_explicit_grants_only(caller);
    let failed_explicit = resolver
        .allowed_servers(Some(&explicit), None)
        .await
        .unwrap();
    assert!(failed_explicit.is_empty());
    resolver.grants.fault = None;
    assert_eq!(
        resolver
            .allowed_servers(Some(&explicit), None)
            .await
            .unwrap(),
        strings(&["test-grant"])
    );
}

#[rstest]
#[case::scoped(AccessScope::Scoped, true, &["test-grant", "test-own", "test-closed"])]
#[case::unresolved(AccessScope::Unresolved, true, &["test-grant", "test-closed"])]
#[case::unscoped(AccessScope::Unscoped, true, &["test-grant", "test-open", "test-own", "test-closed"])]
#[case::disabled(AccessScope::Unresolved, false, &["test-grant", "test-open", "test-own", "test-closed"])]
#[tokio::test]
async fn virtual_key_scope(
    #[case] scope: AccessScope,
    #[case] respects: bool,
    #[case] expected: &[&str],
) {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.settings.respects_scope = respects;
    resolver.grants.access.scope = scope;
    let secret = SecretString::from("test-master");
    let caller = master_key_admin_auth(&hash_token("test-master"), Some(&secret), "test-user")
        .unwrap()
        .unwrap();
    assert_eq!(
        resolver.allowed_servers(Some(&caller), None).await.unwrap(),
        strings(expected)
    );
    resolver.grants.access.server_ids = strings(&["test-open"]);
    let granted_open = resolver.allowed_servers(Some(&caller), None).await.unwrap();
    assert!(granted_open.contains(&"test-open".to_owned()));
    let nonvirtual = auth(r#"{"user_id":"test-user"}"#);
    let nonvirtual_open = resolver
        .allowed_servers(Some(&nonvirtual), None)
        .await
        .unwrap();
    assert!(nonvirtual_open.contains(&"test-own".to_owned()));
}

#[tokio::test]
async fn access_override_and_admin() {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.grants.fault = Some("access");
    let access = ServerAccess {
        server_ids: strings(&["test-closed"]),
        scope: AccessScope::Scoped,
    };
    let caller = auth(r#"{"user_id":"test-user"}"#);
    assert_eq!(
        resolver
            .allowed_servers(Some(&caller), Some(access))
            .await
            .unwrap(),
        strings(&["test-closed", "test-open", "test-own"])
    );
    resolver.grants.admin = true;
    assert_eq!(
        resolver
            .allowed_servers(Some(&caller), Some(ServerAccess::default()))
            .await
            .unwrap(),
        strings(&[
            "test-grant",
            "test-open",
            "test-own",
            "test-pass",
            "test-closed"
        ])
    );
    assert!(
        !resolver
            .grants
            .calls
            .lock()
            .unwrap()
            .contains(&"access:".to_owned())
    );
}

fn managed_caller() -> UserAPIKeyAuth {
    let mut caller = subject(
        r#"{"object_permission":{"object_permission_id":"test-p","mcp_servers":["no-mcp-servers"]}}"#,
    );
    caller.attach_server_only_fields(ServerOnlyFields {
        managed_agent_policy: Some(
            serde_json::from_str(
                r#"{"agent_id":"test-agent","agent_name":"test-agent","agent_card_params":{}}"#,
            )
            .unwrap(),
        ),
        invoked_agent_id: None,
        invoked_agent_policy: None,
        source_team_rpm_limits: None,
    });
    caller
}

#[tokio::test]
async fn managed_policy_precedes_union() {
    let registry = registry();
    let resolver = union(&registry);
    let caller = managed_caller();
    assert_eq!(
        resolver.allowed_servers(Some(&caller), None).await.unwrap(),
        strings(&["test-grant"])
    );
    let limited_managed = resolver
        .allowed_servers(Some(&caller), Some(ServerAccess::default()))
        .await
        .unwrap();
    assert!(limited_managed.is_empty());
    let access = ServerAccess {
        server_ids: strings(&["test-grant"]),
        scope: AccessScope::Scoped,
    };
    assert_eq!(
        resolver
            .allowed_servers(Some(&caller), Some(access))
            .await
            .unwrap(),
        strings(&["test-grant"])
    );
    assert!(resolver.reads.calls.lock().unwrap().is_empty());
    assert!(resolver.cache.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn managed_policy_session_ceiling() {
    let registry = registry();
    let mut resolver = union(&registry);
    let scoped = with_session_resource_server_id(managed_caller(), Some("test-open".to_owned()));
    let outside_resource = resolver.allowed_servers(Some(&scoped), None).await.unwrap();
    assert!(outside_resource.is_empty());
    resolver.grants.fault = Some("managed");
    assert_eq!(
        resolver
            .allowed_servers(Some(&scoped), None)
            .await
            .unwrap_err()
            .to_string(),
        "test-managed"
    );
}

#[tokio::test]
async fn admitted_opt_out_is_not_global() {
    let registry = registry();
    let resolver = union(&registry);
    let caller = subject(
        r#"{"user_id":"test-user","object_permission":{"object_permission_id":"test-p","mcp_servers":["no-mcp-servers"]}}"#,
    );
    let actual = resolver.allowed_servers(Some(&caller), None).await.unwrap();
    assert_eq!(
        actual,
        strings(&["test-grant", "test-open", "test-own", "test-closed"])
    );
}

use support::logs;
use tracing::instrument::WithSubscriber as _;
#[tokio::test]
async fn fallback_and_unknown_are_logged() {
    let registry = registry();
    let mut resolver = union(&registry);
    resolver.grants.fault = Some("access");
    let (buffer, subscriber) = logs();
    resolver
        .allowed_servers(None, None)
        .with_subscriber(subscriber)
        .await
        .unwrap();
    assert!(buffer.text().contains("Failed to get allowed MCP servers; team-level object_permission grants may be dropped. Falling back to global and submitted servers."));
    resolver.grants.fault = None;
    resolver.grants.access.server_ids = strings(&["test-gone"]);
    let (table_logs, table_subscriber) = logs();
    resolver
        .allowed_tables(None)
        .with_subscriber(table_subscriber)
        .await
        .unwrap();
    assert!(
        table_logs
            .text()
            .contains("MCP Server test-gone not found in registry")
    );
}
