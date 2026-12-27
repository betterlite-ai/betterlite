#![cfg(test)]

use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use betterlite_auth::request_quota_view::{RequestQuotaViewExt as _, ServerOnlyFields};
use betterlite_mcp::access::RegistryReads as _;
use betterlite_mcp::allowed_union::{CacheValue, GrantSource as _, ToolsetCache as _};
use betterlite_mcp::auth::object_permission_hydration::reads::ObjectPermissionReads as _;
use betterlite_mcp::server_grants::ToolGrants;
use betterlite_server_mcp::mcp_toolsets_and_sessions::TOOLSET_PATH;

use super::super::Grants;
use super::super::tests::key;
use crate::app::mcp::toolsets::tests::{config, send};
use crate::routes::tests::{ReplicaPair, empty_config, router, state_over};

#[tokio::test]
async fn permission_reads_share_the_write_invalidator() {
    let pair = ReplicaPair::open().await;
    pair.seed(
        r#"INSERT INTO "LiteLLM_MCPToolsetTable" (toolset_id, toolset_name, tools)
        VALUES ('personal', 'docs', '[{"server_id":"doc","tool_name":"read"}]')"#,
    )
    .await;
    let state = state_over(&config(), Some(pair.stores.clone()));
    let grants = Grants::new(&state);
    let input = grants.inputs().await.unwrap();
    let models = input.models();
    let reads = &input.policy(&models);
    let ids = ["personal".to_owned()];
    let first = ToolGrants::from([("doc".to_owned(), vec!["read".to_owned()])]);
    assert_eq!(
        reads.resolve_toolset_grants(&ids, false).await.unwrap(),
        first
    );
    let cache_key = "toolset_perms:personal";
    assert_eq!(
        grants.cache.get(cache_key).await.unwrap(),
        Some(CacheValue::Permissions(first))
    );
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let patch = r#"{"toolset_id":"personal","tools":[{"server_id":"doc","tool_name":"write"}]}"#;
    let updated = send(&app, "PUT", TOOLSET_PATH, patch, StatusCode::OK).await;
    assert!(!updated.is_empty());
    assert_eq!(grants.cache.get(cache_key).await.unwrap(), None);
    let second = ToolGrants::from([("doc".to_owned(), vec!["write".to_owned()])]);
    assert_eq!(
        reads.resolve_toolset_scope(&ids, false).await.unwrap(),
        second
    );
    grants.cache.delete(cache_key).await.unwrap();
    assert_eq!(grants.cache.get(cache_key).await.unwrap(), None);
    pair.close().await;
}

#[tokio::test]
async fn union_uses_scoped_and_admin_access() {
    let grants = Grants::new(&state_over(&empty_config(), None));
    let input = grants.inputs().await.unwrap();
    let models = input.models();
    let reads = &input.policy(&models);
    let admin = key(r#"{"user_role":"proxy_admin"}"#);
    assert!(reads.admin_unscoped(Some(&admin)).await.unwrap());
    let scoped =
        key(r#"{"object_permission":{"object_permission_id":"p","mcp_servers":["docs"]}}"#);
    assert!(!reads.admin_unscoped(Some(&scoped)).await.unwrap());
    let granted = Box::pin(reads.access(Some(&scoped))).await.unwrap();
    assert_eq!(granted.server_ids, ["docs"]);
    assert!(
        Box::pin(reads.managed_servers(None))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        reads
            .managed_servers(Some(&scoped))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn managed_servers_use_the_agent_permission() {
    let pair = ReplicaPair::open().await;
    pair.seed(r#"
        INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, mcp_servers)
            VALUES ('bot-grant', ARRAY['docs']);
        INSERT INTO "LiteLLM_AgentsTable" (agent_id,agent_name,agent_card_params,created_by,updated_by,object_permission_id)
            VALUES ('bot','bot','{}','test','test','bot-grant');
    "#).await;
    let grants = Grants::new(&state_over(&empty_config(), Some(pair.stores.clone())));
    let input = grants.inputs().await.unwrap();
    let models = input.models();
    let reads = &input.policy(&models);
    let mut agent = key(r#"{"agent_id":"bot"}"#);
    let policy =
        serde_json::from_str(r#"{"agent_id":"bot","agent_name":"bot","agent_card_params":{}}"#)
            .unwrap();
    agent.attach_server_only_fields(ServerOnlyFields {
        invoked_agent_id: None,
        invoked_agent_policy: None,
        source_team_rpm_limits: None,
        managed_agent_policy: Some(policy),
    });
    let allowed = Box::pin(reads.managed_servers(Some(&agent))).await.unwrap();
    assert_eq!(allowed, ["docs"]);
    pair.close().await;
}
