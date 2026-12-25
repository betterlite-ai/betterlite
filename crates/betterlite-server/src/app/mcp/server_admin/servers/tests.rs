#![cfg(test)]

use std::sync::Arc;

use betterlite_db::managed_resource_rows::mcp::McpEnvVarScope;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_mcp::server_payload::request::NewMCPServerRequest;
use betterlite_server_mcp::mcp::server_admin::ports::McpServerStore as _;
use betterlite_server_mcp::mcp::server_writes::{
    ServerWriteError, TokenCacheInvalidation as _, row_request,
};

use super::ServerRows;
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};

const PAYLOAD: &str = r#"{"server_id":"test-srv-1","server_name":"test-weather","url":"https://mcp.example.test/sse","env_vars":[{"name":"API_KEY","value":"secret","scope":"user"}]}"#;

fn rows() -> ServerRows {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    ServerRows {
        tables: mcp.core.credentials.clone(),
        caches: Arc::clone(&mcp.tokens.caches),
    }
}

#[tokio::test]
async fn reads_without_a_database_fail_like_the_missing_client() {
    let store = rows();
    assert!(store.tables.is_none());
    let read = store.get_server("test-srv-1").await.unwrap_err();
    assert!(matches!(
        read,
        McpTableError::Database(DbError::NoDbConnected)
    ));
    let listing = store.get_all_servers().await.unwrap_err();
    assert!(matches!(
        listing,
        McpTableError::Database(DbError::NoDbConnected)
    ));
}

#[tokio::test]
async fn writes_without_a_database_fail_like_the_missing_client() {
    let store = rows();
    let payload: NewMCPServerRequest = serde_json::from_str(PAYLOAD).unwrap();
    let created = store.create(&payload, "default_user_id").await.unwrap_err();
    assert!(matches!(
        created,
        ServerWriteError::Table(McpTableError::Database(DbError::NoDbConnected))
    ));
    let deleted = store.delete("test-srv-1").await.unwrap_err();
    assert!(matches!(
        deleted,
        ServerWriteError::Table(McpTableError::Database(DbError::NoDbConnected))
    ));
}

#[test]
fn a_create_payload_keeps_its_wire_names_and_env_vars() {
    let payload: NewMCPServerRequest = serde_json::from_str(PAYLOAD).unwrap();
    let request = row_request(&payload).unwrap();
    assert_eq!(request.server_id.as_deref(), Some("test-srv-1"));
    assert_eq!(request.server_name.as_deref(), Some("test-weather"));
    let entries = request.env_vars.unwrap();
    assert_eq!(entries[0].name, "API_KEY");
    assert_eq!(entries[0].value, Some(Some("secret".to_owned())));
    assert_eq!(entries[0].scope, Some(Some(McpEnvVarScope::User)));
}

#[tokio::test]
async fn a_token_cache_invalidation_never_fails_the_delete() {
    let store = rows();
    store
        .caches
        .invalidate("test-user", "test-srv-1")
        .await
        .unwrap();
}
