#![cfg(test)]

use std::sync::Arc;

use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::oauth_token_resolution::TokenResolutionError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_mcp::server_payload::request::NewMCPServerRequest;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp::server_admin::ports::{
    McpServerStore as _, McpTokenMaintenance as _,
};
use betterlite_server_mcp::mcp::server_writes::ServerWriteError;

use super::Store;
use crate::app::mcp::server_admin::tests::{CREATE, config, database_state};
use crate::app::mcp::state::McpState;
use crate::routes::tests::state_for;
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;

fn store_for(state: &Arc<ServerState>) -> Store {
    let mcp = McpState::shared(state);
    Store {
        credentials: Arc::clone(&mcp.tokens.credentials),
        caches: Arc::clone(&mcp.tokens.caches),
        publish: redis_config_change_publisher(None),
    }
}

#[tokio::test]
async fn absent_database_errors_keep_their_source() {
    let state = state_for(&config());
    let store = store_for(&state);
    assert!(matches!(
        store.get_server("docs").await,
        Err(McpTableError::Database(DbError::NoDbConnected))
    ));
    assert!(matches!(
        store.get_all_servers().await,
        Err(McpTableError::Database(DbError::NoDbConnected))
    ));
    assert!(matches!(
        store.purge("docs").await,
        Err(TokenResolutionError::Table(McpTableError::Database(
            DbError::NoDbConnected
        )))
    ));
    let request: NewMCPServerRequest = serde_json::from_str(CREATE).unwrap();
    assert!(matches!(
        store.create(&request, "admin").await,
        Err(ServerWriteError::Table(McpTableError::Database(
            DbError::NoDbConnected
        )))
    ));
}

#[tokio::test]
async fn reads_distinguish_drafts_and_purge_counts_only_the_requested_grants() {
    let db = AgentDatabase::start().await;
    db.run(
        r#"INSERT INTO "LiteLLM_MCPServerTable" (server_id, approval_status, mcp_access_groups)
        VALUES ('docs', 'active', '{}'), ('draft', 'draft', '{}');
        INSERT INTO "LiteLLM_MCPUserCredentials" (id, user_id, server_id, credential_b64)
        VALUES ('a', 'amy', 'docs', encode('{"type":"oauth2"}', 'base64')),
               ('b', 'ben', 'docs', encode('{"type":"oauth2"}', 'base64')),
               ('c', 'amy', 'other', encode('{"type":"oauth2"}', 'base64'))"#,
    )
    .await;
    let state = database_state(&db);
    let store = store_for(&state);
    let draft = store.get_server("draft").await.unwrap().unwrap();
    assert_eq!(draft.approval_status.as_deref(), Some("draft"));
    let active = store.get_all_servers().await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].server_id, "docs");
    assert_eq!(store.purge("docs").await.unwrap(), 2);
    assert_eq!(store.purge("docs").await.unwrap(), 0);
    assert_eq!(store.purge("other").await.unwrap(), 1);
    db.close().await;
}
