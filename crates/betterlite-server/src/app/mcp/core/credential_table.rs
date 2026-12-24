use std::sync::Arc;

use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_redis::config_sync::publish::PublishChange;

// the per-user MCP credential table over the proxy's database: the BYOK token route writes it and the identity binding reads it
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
