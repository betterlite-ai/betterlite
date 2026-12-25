#![cfg(test)]

use std::sync::Arc;

use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::oauth_token_resolution::TokenResolutionError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_mcp::mcp::server_admin::ports::McpTokenMaintenance as _;

use super::ServerTokenMaintenance;
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};

const SERVER: &str = r#"{"server_id":"s1","transport":"sse","url":"https://mcp.example/sse","auth_type":"oauth2","oauth2_flow":"authorization_code","token_url":"https://issuer.example/token"}"#;

fn row(json: &str) -> McpServerTable {
    serde_json::from_str(json).unwrap()
}

fn maintenance() -> ServerTokenMaintenance {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    ServerTokenMaintenance {
        credentials: mcp.core.credentials.clone(),
        cipher: Arc::clone(&mcp.core.registry.parts.cipher),
        caches: Arc::clone(&mcp.tokens.caches),
    }
}

#[tokio::test]
async fn an_unchanged_mint_identity_keeps_the_tokens() {
    let tokens = maintenance();
    assert!(!tokens.identity_changed(&row(SERVER), &row(SERVER)));
}

#[tokio::test]
async fn a_new_token_url_is_a_mint_identity_change() {
    let tokens = maintenance();
    let moved = SERVER.replace("issuer.example/token", "issuer.example/v2/token");
    assert!(tokens.identity_changed(&row(SERVER), &row(&moved)));
}

#[tokio::test]
async fn a_purge_without_a_database_fails_like_the_missing_client() {
    let tokens = maintenance();
    assert!(tokens.credentials.is_none());
    let failure = tokens.purge("s1").await.unwrap_err();
    assert!(matches!(
        failure,
        TokenResolutionError::Table(McpTableError::Database(DbError::NoDbConnected))
    ));
}
