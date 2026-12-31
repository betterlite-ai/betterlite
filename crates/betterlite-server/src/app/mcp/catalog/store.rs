use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access;
use betterlite_db::mcp::table_access::rows::{KeyValues, server_id_of};
use betterlite_db::mcp::table_access::server_reads::get_mcp_server;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp::table_access::types::{MCPSubmissionsSummary, McpTableError};
use betterlite_db::mcp::table_access::user_tables::db_find_user_credential_rows;
use betterlite_db::mcp_stored_contracts::PinnedMCPTool;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_mcp::server_payload::request::NewMCPServerRequest;
use betterlite_server_mcp::mcp::catalog_views::ports::CatalogDatabase;
use betterlite_server_mcp::mcp::server_writes::{CreatedServer, ServerWriteError};
// ast-grep-ignore: no-long-names - B4712 exposes the atomic insert under LiteLLM's name.
use betterlite_server_mcp::mcp::server_writes::create::create_mcp_server_if_identifier_free as create_if_free;
use betterlite_server_mcp::mcp::server_writes::store::PostgresServerWrites;
use betterlite_server_mcp::mcp::submission_review::DbReads;

use super::Catalog;

impl Catalog {
    pub(super) fn table(&self) -> Result<McpTableStore<'_>, McpTableError> {
        McpTableStore::new(
            self.mcp
                .tokens
                .credentials
                .stores
                .as_ref()
                .map(RoutedStores::client),
            Arc::clone(&self.publish),
        )
    }
}

#[async_trait]
impl CatalogDatabase for Catalog {
    async fn server_tables(&self) -> Result<Vec<McpServerTable>, McpTableError> {
        // The group listing needs only the groups and the two required server fields.
        // Never fetch or decrypt credentials for this projection.
        let client = self.table()?.reader().session().await?;
        let rows = client
            .query(
                r#"SELECT row_to_json(projected)::text FROM (
                    SELECT server_id, transport, COALESCE(mcp_access_groups, '{}') AS mcp_access_groups
                    FROM "LiteLLM_MCPServerTable"
                ) AS projected"#,
                &[],
            )
            .await
            .map_err(backend)?;
        let mut servers = Vec::with_capacity(rows.len());
        for row in &rows {
            let projected: &str = row.try_get(0).map_err(backend)?;
            servers.push(serde_json::from_str(projected).map_err(McpTableError::Json)?);
        }
        Ok(servers)
    }
    async fn server(&self, server_id: &str) -> Result<Option<McpServerTable>, McpTableError> {
        get_mcp_server(
            &self.table()?,
            &self.mcp.tokens.credentials.cipher,
            server_id,
        )
        .await
    }
    async fn credential_server_ids(
        &self,
        user_id: &str,
        server_ids: &[String],
    ) -> Result<BTreeSet<String>, McpTableError> {
        let filter = KeyValues::from([("user_id", user_id.to_owned())]);
        let rows = db_find_user_credential_rows(&self.table()?, Some(&filter)).await?;
        let requested: BTreeSet<_> = server_ids.iter().collect();
        let mut ids = BTreeSet::new();
        for row in &rows {
            let id = server_id_of(row)?;
            if requested.contains(&id) {
                ids.insert(id);
            }
        }
        Ok(ids)
    }
}

#[async_trait]
impl DbReads for Catalog {
    async fn get_mcp_server(
        &self,
        server_id: &str,
    ) -> Result<Option<McpServerTable>, McpTableError> {
        self.server(server_id).await
    }
    async fn get_mcp_submissions(&self) -> Result<MCPSubmissionsSummary, McpTableError> {
        table_access::get_mcp_submissions(&self.table()?, &self.mcp.tokens.credentials.cipher).await
    }

    async fn approve_mcp_server(
        &self,
        server_id: &str,
        touched_by: &str,
    ) -> Result<McpServerTable, McpTableError> {
        Decision::Approve.apply(self, server_id, touched_by).await
    }
    async fn reject_mcp_server(
        &self,
        server_id: &str,
        touched_by: &str,
        review_notes: Option<&str>,
    ) -> Result<McpServerTable, McpTableError> {
        Decision::Reject(review_notes)
            .apply(self, server_id, touched_by)
            .await
    }
    async fn set_mcp_server_pinned_tools(
        &self,
        server_id: &str,
        pinned_tools: Option<&BTreeMap<String, PinnedMCPTool>>,
        touched_by: &str,
    ) -> Result<Option<McpServerTable>, McpTableError> {
        let cipher = &self.mcp.tokens.credentials.cipher;
        table_access::set_mcp_server_pinned_tools(
            &self.table()?,
            cipher,
            server_id,
            pinned_tools,
            touched_by,
        )
        .await
    }
    async fn create_if_identifier_free(
        &self,
        payload: &NewMCPServerRequest,
        touched_by: &str,
    ) -> Result<CreatedServer, ServerWriteError> {
        let credentials = &self.mcp.tokens.credentials;
        let stores = credentials
            .stores
            .as_ref()
            .ok_or(DbError::NoDbConnected)
            .map_err(McpTableError::from)?;
        let writes = PostgresServerWrites {
            client: stores.client(),
            publish: Arc::clone(&self.publish),
        };
        let bytes = serde_json::to_vec(payload).map_err(ServerWriteError::Json)?;
        let request = serde_json::from_slice(&bytes).map_err(ServerWriteError::Json)?;
        create_if_free(&writes, &credentials.cipher, &request, touched_by).await
    }
}

enum Decision<'review> {
    Approve,
    Reject(Option<&'review str>),
}

impl Decision<'_> {
    async fn apply(
        self,
        catalog: &Catalog,
        server_id: &str,
        touched_by: &str,
    ) -> Result<McpServerTable, McpTableError> {
        let table = catalog.table()?;
        let cipher = &catalog.mcp.tokens.credentials.cipher;
        match self {
            Self::Approve => {
                table_access::approve_mcp_server(&table, cipher, server_id, touched_by).await
            }
            Self::Reject(notes) => {
                table_access::reject_mcp_server(&table, cipher, server_id, touched_by, notes).await
            }
        }
    }
}
