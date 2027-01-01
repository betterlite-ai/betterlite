mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::managed_resource_rows::ManagedRowsDecodeError;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::get_all_mcp_servers;
use betterlite_db::mcp::table_access::rows::{RowFields, ServerUpdate};
use betterlite_db::mcp::table_access::server_reads::get_mcp_server;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp::table_access::types::{
    LockedWrite, LockedWriteOutcome, McpTableError, ServerWrite,
};
use betterlite_db::mcp_server_encoding::request::FieldsSet;
use betterlite_db::mcp_stored_contracts::MAX_STORED_BYTES;
use betterlite_db::oauth_token_resolution::{
    TokenResolutionError, mcp_oauth_token_identity, purge_server_oauth_credentials,
};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_mcp::server_payload::request::{NewMCPServerRequest, UpdateMCPServerRequest};
use betterlite_redis::config_sync::publish::PublishChange;
use betterlite_server_mcp::mcp::server_admin::ports::{McpServerStore, McpTokenMaintenance};
// ast-grep-ignore: no-long-names - B4712 names the atomic insert after LiteLLM's function
use betterlite_server_mcp::mcp::server_writes::create::create_mcp_server_if_identifier_free as create_if_free;
use betterlite_server_mcp::mcp::server_writes::delete::delete_mcp_server;
use betterlite_server_mcp::mcp::server_writes::store::PostgresServerWrites;
use betterlite_server_mcp::mcp::server_writes::update::update_mcp_server;
use betterlite_server_mcp::mcp::server_writes::{
    ChildTable, CreatedServer, DeletedServer, ServerWriteError, ServerWriteStore, UpdatedServer,
};
use chrono::{DateTime, Utc};
use serde::de::IgnoredAny;

use crate::app::mcp::tokens::per_user::{Caches, Credentials};

pub(super) struct Store {
    pub(super) credentials: Arc<Credentials>,
    pub(super) caches: Arc<Caches>,
    pub(super) publish: PublishChange<TableError>,
}

impl Store {
    fn table(&self) -> Result<McpTableStore<'_>, McpTableError> {
        McpTableStore::new(
            self.credentials.stores.as_ref().map(RoutedStores::client),
            Arc::clone(&self.publish),
        )
    }

    fn writes(&self) -> Result<PostgresServerWrites<'_>, McpTableError> {
        let stores = self
            .credentials
            .stores
            .as_ref()
            .ok_or(DbError::NoDbConnected)?;
        Ok(PostgresServerWrites {
            client: stores.client(),
            publish: Arc::clone(&self.publish),
        })
    }
}

#[async_trait]
impl McpServerStore for Store {
    async fn get_server(&self, server_id: &str) -> Result<Option<McpServerTable>, McpTableError> {
        get_mcp_server(&self.table()?, &self.credentials.cipher, server_id).await
    }

    async fn get_all_servers(&self) -> Result<Vec<McpServerTable>, McpTableError> {
        get_all_mcp_servers(&self.table()?, &self.credentials.cipher, None).await
    }

    async fn create(
        &self,
        payload: &NewMCPServerRequest,
        touched_by: &str,
    ) -> Result<CreatedServer, ServerWriteError> {
        let request = serde_json::to_vec(payload)
            .and_then(|bytes| serde_json::from_slice(&bytes))
            .map_err(ServerWriteError::Json)?;
        let cipher = &self.credentials.cipher;
        create_if_free(&self.writes()?, cipher, &request, touched_by).await
    }

    async fn update(
        &self,
        payload: &UpdateMCPServerRequest,
        touched_by: &str,
        fields_set: &FieldsSet,
    ) -> Result<UpdatedServer, ServerWriteError> {
        let bytes = serde_json::to_vec(payload).map_err(ServerWriteError::Json)?;
        let model: BTreeMap<String, IgnoredAny> =
            serde_json::from_slice(&bytes).map_err(ServerWriteError::Json)?;
        // The wider database request supplies null defaults for create-only fields.
        if let Some(name) = fields_set.iter().find(|key| !model.contains_key(*key)) {
            return Err(ServerWriteError::UnknownColumn { name: name.clone() });
        }
        let request = serde_json::from_slice(&bytes).map_err(ServerWriteError::Json)?;
        let writes = CheckedWrites(self.writes()?);
        let cipher = &self.credentials.cipher;
        update_mcp_server(&writes, cipher, &request, touched_by, fields_set).await
    }

    async fn delete(&self, server_id: &str) -> Result<Option<DeletedServer>, ServerWriteError> {
        delete_mcp_server(&self.writes()?, server_id, self.caches.as_ref()).await
    }
}

// Only the write store sees the encrypted fields retained by the credential merge.
struct CheckedWrites<'db>(PostgresServerWrites<'db>);

fn check_credentials(update: &ServerUpdate) -> Result<(), McpTableError> {
    if let Some(blob) = update.data.0.get("credentials") {
        // ExistingRow decodes the JSON string, including its outer quotes and escapes.
        let len = serde_json::to_vec(blob).map_err(McpTableError::Json)?.len();
        if len > MAX_STORED_BYTES {
            return Err(McpTableError::Decode(ManagedRowsDecodeError::TooLarge {
                len,
            }));
        }
    }
    Ok(())
}

impl ServerWriteStore for CheckedWrites<'_> {
    async fn update_server(&self, update: ServerUpdate) -> Result<Option<JsonData>, McpTableError> {
        check_credentials(&update)?;
        self.0.update_server(update).await
    }

    async fn write_if_identifier_free(
        &self,
        request: LockedWrite,
    ) -> Result<LockedWriteOutcome, McpTableError> {
        if let ServerWrite::Update(update) = &request.write {
            check_credentials(update)?;
        }
        self.0.write_if_identifier_free(request).await
    }

    async fn find_server(&self, server_id: &str) -> Result<Option<JsonData>, McpTableError> {
        self.0.find_server(server_id).await
    }

    async fn find_drafts(&self) -> Result<Vec<JsonData>, McpTableError> {
        self.0.find_drafts().await
    }

    async fn find_draft_updated_since(
        &self,
        server_id: &str,
        cutoff: DateTime<Utc>,
    ) -> Result<Option<JsonData>, McpTableError> {
        self.0.find_draft_updated_since(server_id, cutoff).await
    }

    async fn create_server(&self, data: RowFields) -> Result<JsonData, McpTableError> {
        self.0.create_server(data).await
    }

    async fn delete_server(&self, server_id: &str) -> Result<Option<JsonData>, McpTableError> {
        self.0.delete_server(server_id).await
    }

    async fn credential_user_ids(&self, server_id: &str) -> Result<Vec<String>, McpTableError> {
        self.0.credential_user_ids(server_id).await
    }

    async fn delete_children(
        &self,
        table: ChildTable,
        server_id: &str,
    ) -> Result<(), McpTableError> {
        self.0.delete_children(table, server_id).await
    }
}

#[async_trait]
impl McpTokenMaintenance for Store {
    fn identity_changed(&self, before: &McpServerTable, after: &McpServerTable) -> bool {
        let cipher = &self.credentials.cipher;
        mcp_oauth_token_identity(before, cipher) != mcp_oauth_token_identity(after, cipher)
    }

    async fn purge(&self, server_id: &str) -> Result<usize, TokenResolutionError> {
        purge_server_oauth_credentials(
            &self.table()?,
            &self.credentials.cipher,
            self.caches.as_ref(),
            server_id,
        )
        .await
    }
}
