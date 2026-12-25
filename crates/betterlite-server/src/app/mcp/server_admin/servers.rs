mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::get_all_mcp_servers;
use betterlite_db::mcp::table_access::server_reads::get_mcp_server;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_server_encoding::request::{FieldsSet, McpServerRequest};
use betterlite_db::oauth_token_resolution::invalidate_user_token_cache;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_mcp::server_payload::request::{NewMCPServerRequest, UpdateMCPServerRequest};
use betterlite_server_mcp::mcp::server_admin::ports::McpServerStore;
// ast-grep-ignore: no-long-names
use betterlite_server_mcp::mcp::server_writes::create::create_mcp_server_if_identifier_free as create_if_free;
use betterlite_server_mcp::mcp::server_writes::delete::delete_mcp_server;
use betterlite_server_mcp::mcp::server_writes::store::PostgresServerWrites;
use betterlite_server_mcp::mcp::server_writes::update::update_mcp_server;
use betterlite_server_mcp::mcp::server_writes::{
    CreatedServer, DeletedServer, ServerWriteError, TokenCacheError, TokenCacheInvalidation,
    UpdatedServer, row_request,
};
use serde::Serialize;

use crate::app::mcp::core::credential_table::CredentialTable;
use crate::app::mcp::tokens::per_user::ServerTokenCaches;

// B4711's reads and B4712's writes over the MCP table handle McpCore opens once, with the token caches a delete clears
pub struct ServerRows {
    // None without a database: every call then fails as LiteLLM's read of a missing prisma_client does
    pub tables: Option<Arc<CredentialTable>>,
    pub caches: Arc<ServerTokenCaches>,
}

impl ServerRows {
    fn table(&self) -> Result<&CredentialTable, McpTableError> {
        self.tables
            .as_deref()
            .ok_or_else(|| McpTableError::from(DbError::NoDbConnected))
    }

    // a write opens the table and encodes its payload as the row encoder's request
    fn prepared<T>(
        &self,
        payload: &T,
    ) -> Result<(&CredentialTable, McpServerRequest), ServerWriteError>
    where
        T: Serialize,
    {
        Ok((
            self.table()?,
            row_request(payload).map_err(ServerWriteError::Json)?,
        ))
    }
}

#[async_trait]
impl McpServerStore for ServerRows {
    async fn get_server(&self, server_id: &str) -> Result<Option<McpServerTable>, McpTableError> {
        let table = self.table()?;
        get_mcp_server(&table.rows()?, &table.cipher, server_id).await
    }

    async fn get_all_servers(&self) -> Result<Vec<McpServerTable>, McpTableError> {
        let table = self.table()?;
        // get_all_mcp_servers with no approval_status leaves the drafts out
        get_all_mcp_servers(&table.rows()?, &table.cipher, None).await
    }

    async fn create(
        &self,
        payload: &NewMCPServerRequest,
        touched_by: &str,
    ) -> Result<CreatedServer, ServerWriteError> {
        let (table, request) = self.prepared(payload)?;
        create_if_free(&writes(table), &table.cipher, &request, touched_by).await
    }

    async fn update(
        &self,
        payload: &UpdateMCPServerRequest,
        touched_by: &str,
        fields_set: &FieldsSet,
    ) -> Result<UpdatedServer, ServerWriteError> {
        let (table, request) = self.prepared(payload)?;
        update_mcp_server(
            &writes(table),
            &table.cipher,
            &request,
            touched_by,
            fields_set,
        )
        .await
    }

    async fn delete(&self, server_id: &str) -> Result<Option<DeletedServer>, ServerWriteError> {
        let table = self.table()?;
        delete_mcp_server(&writes(table), server_id, self.caches.as_ref()).await
    }
}

// delete_mcp_server's default invalidate_token_cache: the manager's one invalidation over the caches B8622 builds
impl TokenCacheInvalidation for ServerTokenCaches {
    async fn invalidate(&self, user_id: &str, server_id: &str) -> Result<(), TokenCacheError> {
        invalidate_user_token_cache(self, user_id, server_id).await;
        Ok(())
    }
}

// B4712's write store over the handle's one client, opened per call as LiteLLM reads prisma_client per call
fn writes(table: &CredentialTable) -> PostgresServerWrites<'_> {
    PostgresServerWrites {
        client: PrismaClient {
            writer: &table.db,
            reader: &table.db,
            availability: &table.availability,
        },
        publish: Arc::clone(&table.publish),
    }
}
