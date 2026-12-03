#![cfg(test)]
use super::{LiveUnionReads, map_submitted, map_toolsets};
use betterlite_config::sections::mcp_toolset_storage::sql::MCPToolsetRepository;
use betterlite_config::sections::mcp_toolset_storage::{MCPToolset, MCPToolsetStorageError};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_mcp::allowed_union::{ToolRef, ToolsetRow, UnionReads as _};

#[test]
fn maps_rows_and_errors() {
    assert_eq!(
        map_submitted(Ok(vec!["test-id".to_owned()])).unwrap(),
        ["test-id"]
    );
    assert_eq!(
        map_submitted(Err(McpTableError::MissingServerId))
            .unwrap_err()
            .to_string(),
        "the stored MCP server row has no server_id"
    );
    let rows: Vec<MCPToolset> = serde_json::from_str(r#"[{"toolset_id":"test-id","toolset_name":"test-set","tools":[{"server_id":"test-server","tool_name":"test-native_tool"}]}]"#).unwrap();
    assert_eq!(
        map_toolsets(Ok(rows)).unwrap(),
        [ToolsetRow {
            tools: vec![ToolRef {
                server_id: "test-server".to_owned(),
                tool_name: "test-native_tool".to_owned()
            }]
        }]
    );
    let failure = MCPToolsetStorageError::Table(TableError::MissingRow);
    assert_eq!(
        map_toolsets(Err(failure)).unwrap_err().to_string(),
        "statement returned no row"
    );
}

#[tokio::test]
async fn missing_database_is_empty() {
    let reads: LiveUnionReads<'_, McpTableStore<'_>, MCPToolsetRepository<'_>> = LiveUnionReads {
        submitted: None,
        toolsets: None,
    };
    assert!(!reads.has_database());
    assert!(
        reads
            .submitted_server_ids("test-user")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        reads
            .toolsets(&["test-id".to_owned()], true)
            .await
            .unwrap()
            .is_empty()
    );
}

use betterlite_config::sections::mcp_toolset_storage::table::{
    ToolsetFilter, ToolsetRow as StoredRow, ToolsetTable, ToolsetUpdate,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp::table_access::{
    filter::FindServers, rows::ServerUpdate, types::McpServerAccess,
};
use rstest::rstest;
use std::future::{Future, ready};
use std::sync::{Mutex, PoisonError};
struct Store {
    calls: Mutex<Vec<String>>,
}
impl McpServerAccess for Store {
    fn find_servers(
        &self,
        request: &FindServers,
    ) -> impl Future<Output = Result<Vec<JsonData>, McpTableError>> + Send {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("submitted:{:?}", request.filter));
        ready(serde_json::from_str(r#"[{"server_id":"test-server"}]"#).map_err(McpTableError::Json))
    }
    fn update_server(
        &self,
        _request: &ServerUpdate,
    ) -> impl Future<Output = Result<Option<JsonData>, McpTableError>> + Send {
        ready(Err(McpTableError::ServerNotFound {
            server_id: "test-update".to_owned(),
        }))
    }
}
impl ToolsetTable for Store {
    fn find_many(
        &self,
        filter: ToolsetFilter,
        use_writer: bool,
    ) -> impl Future<Output = Result<Vec<StoredRow>, MCPToolsetStorageError>> + Send {
        let ToolsetFilter::Ids(ids) = filter else {
            return ready(Err(MCPToolsetStorageError::Table(TableError::MissingRow)));
        };
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{}:{use_writer}", ids.join(",")));
        ready(Ok(vec![StoredRow {
            toolset_id: "test-set".to_owned(),
            toolset_name: "test-set".to_owned(),
            description: None,
            tools: Some(r#"[{"server_id":"test-server","tool_name":"test-tool"}]"#.to_owned()),
            created_at: None,
            created_by: None,
            updated_at: None,
            updated_by: None,
        }]))
    }
    fn create(
        &self,
        _row: StoredRow,
    ) -> impl Future<Output = Result<StoredRow, MCPToolsetStorageError>> + Send {
        ready(Err(MCPToolsetStorageError::Table(TableError::MissingRow)))
    }
    fn find_unique(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<Option<StoredRow>, MCPToolsetStorageError>> + Send {
        ready(Err(MCPToolsetStorageError::Table(TableError::MissingRow)))
    }
    fn find_first_by_name(
        &self,
        _name: &str,
    ) -> impl Future<Output = Result<Option<StoredRow>, MCPToolsetStorageError>> + Send {
        ready(Err(MCPToolsetStorageError::Table(TableError::MissingRow)))
    }
    fn update(
        &self,
        _id: &str,
        _update: ToolsetUpdate,
    ) -> impl Future<Output = Result<Option<StoredRow>, MCPToolsetStorageError>> + Send {
        ready(Err(MCPToolsetStorageError::Table(TableError::MissingRow)))
    }
    fn delete(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<Option<StoredRow>, MCPToolsetStorageError>> + Send {
        ready(Err(MCPToolsetStorageError::Table(TableError::MissingRow)))
    }
}
#[rstest]
#[case::replica(false)]
#[case::writer(true)]
#[tokio::test]
async fn production_ports(#[case] fresh: bool) {
    let store = Store {
        calls: Mutex::new(Vec::new()),
    };
    let reads = LiveUnionReads {
        submitted: Some(&store),
        toolsets: Some(&store),
    };
    assert!(reads.has_database());
    assert_eq!(
        reads.submitted_server_ids("test-user").await.unwrap(),
        ["test-server"]
    );
    assert_eq!(
        reads
            .toolsets(&["test-set".to_owned()], fresh)
            .await
            .unwrap(),
        [ToolsetRow {
            tools: vec![ToolRef {
                server_id: "test-server".to_owned(),
                tool_name: "test-tool".to_owned()
            }]
        }]
    );
    assert_eq!(
        *store.calls.lock().unwrap(),
        [
            "submitted:Some(SubmittedByActive { user_id: \"test-user\" })".to_owned(),
            format!("test-set:{fresh}")
        ]
    );
}
