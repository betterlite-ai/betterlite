use std::sync::Arc;

use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_user_credentials::rows::{CredentialRows, CredentialScope};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_redis::config_sync::publish::PublishChange;

// the per-user MCP credential table over the proxy's database: the BYOK token route writes it and the identity binding reads it
#[derive(Clone)]
pub struct CredentialTable {
    pub db: Arc<PostgresStore>,
    pub availability: Arc<Availability>,
    pub publish: PublishChange<TableError>,
    pub cipher: Arc<DbCipher>,
}

impl CredentialTable {
    pub fn rows(&self) -> Result<McpTableStore<'_>, McpTableError> {
        let client = PrismaClient {
            writer: &self.db,
            reader: &self.db,
            availability: &self.availability,
        };
        McpTableStore::new(Some(client), Arc::clone(&self.publish))
    }
}

// the per-user token store's reads and writes open the table per call, as LiteLLM reads prisma_client per call
impl CredentialRows for CredentialTable {
    async fn find_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<Option<JsonData>, McpTableError> {
        self.rows()?.find_credential(user_id, server_id).await
    }

    async fn find_credentials(
        &self,
        scope: CredentialScope<'_>,
    ) -> Result<Vec<JsonData>, McpTableError> {
        self.rows()?.find_credentials(scope).await
    }

    async fn upsert_credential(
        &self,
        user_id: &str,
        server_id: &str,
        credential_b64: &str,
    ) -> Result<(), McpTableError> {
        self.rows()?
            .upsert_credential(user_id, server_id, credential_b64)
            .await
    }

    async fn delete_credential(&self, user_id: &str, server_id: &str) -> Result<(), McpTableError> {
        self.rows()?.delete_credential(user_id, server_id).await
    }
}
