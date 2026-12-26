#![cfg(test)]

use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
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
        reads.get(cache_key).await.unwrap(),
        Some(CacheValue::Permissions(first))
    );
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let patch = r#"{"toolset_id":"personal","tools":[{"server_id":"doc","tool_name":"write"}]}"#;
    let updated = send(&app, "PUT", TOOLSET_PATH, patch, StatusCode::OK).await;
    assert!(!updated.is_empty());
    assert_eq!(reads.get(cache_key).await.unwrap(), None);
    let second = ToolGrants::from([("doc".to_owned(), vec!["write".to_owned()])]);
    assert_eq!(
        reads.resolve_toolset_scope(&ids, false).await.unwrap(),
        second
    );
    reads.delete(cache_key).await.unwrap();
    assert_eq!(reads.get(cache_key).await.unwrap(), None);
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
    assert_eq!(
        Box::pin(reads.managed_servers(Some(&scoped)))
            .await
            .unwrap(),
        ["docs"]
    );
}
