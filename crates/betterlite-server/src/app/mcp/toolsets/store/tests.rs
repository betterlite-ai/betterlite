#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::mcp_toolset_storage::table::Patch;
use betterlite_config::sections::mcp_toolset_storage::{
    MCPToolsetStorageError, NewMCPToolsetRequest, UpdateMCPToolsetRequest,
};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp_toolsets_and_sessions::ports::McpToolsetStore as _;

use super::ToolsetStore;

fn detached() -> ToolsetStore {
    ToolsetStore {
        db: None,
        availability: Arc::new(Availability::default()),
        publish: redis_config_change_publisher(None),
    }
}

fn no_database(error: &MCPToolsetStorageError) -> bool {
    matches!(
        error,
        MCPToolsetStorageError::Table(TableError::Database(DbError::NoDbConnected))
    )
}

#[tokio::test]
async fn a_store_without_a_database_answers_no_db_connected_on_every_row_call() {
    let store = detached();
    let created = NewMCPToolsetRequest {
        toolset_name: String::from("search-tools"),
        description: None,
        tools: Vec::new(),
    };
    let update = UpdateMCPToolsetRequest {
        toolset_id: String::from("toolset-1"),
        toolset_name: Patch::Set(String::from("renamed")),
        description: Patch::Keep,
        tools: Patch::Keep,
    };
    assert!(no_database(
        &store.create(&created, "admin").await.unwrap_err()
    ));
    assert!(no_database(&store.get("toolset-1").await.unwrap_err()));
    assert!(no_database(
        &store.update(&update, "admin").await.unwrap_err()
    ));
    assert!(no_database(&store.delete("toolset-1").await.unwrap_err()));
}

#[tokio::test]
async fn a_list_without_a_database_answers_no_toolsets() {
    let store = detached();
    assert!(store.list(None).await.is_empty());
    let ids = [String::from("toolset-1")];
    assert!(store.list(Some(ids.as_slice())).await.is_empty());
}
