mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::oauth_token_resolution::{
    TokenResolutionError, mcp_oauth_token_identity, purge_server_oauth_credentials,
};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_server_mcp::mcp::server_admin::ports::McpTokenMaintenance;

use crate::app::mcp::core::credential_table::CredentialTable;
use crate::app::mcp::tokens::per_user::ServerTokenCaches;

// B4715's token identity and purge over the per-user credential table and the token caches B8622 builds once
pub struct ServerTokenMaintenance {
    // None without a database: the purge then fails as LiteLLM's read on a missing prisma_client does
    pub credentials: Option<Arc<CredentialTable>>,
    pub cipher: Arc<DbCipher>,
    pub caches: Arc<ServerTokenCaches>,
}

#[async_trait]
impl McpTokenMaintenance for ServerTokenMaintenance {
    fn identity_changed(&self, before: &McpServerTable, after: &McpServerTable) -> bool {
        mcp_oauth_token_identity(before, &self.cipher)
            != mcp_oauth_token_identity(after, &self.cipher)
    }

    async fn purge(&self, server_id: &str) -> Result<usize, TokenResolutionError> {
        let Some(credentials) = self.credentials.as_ref() else {
            let missing = McpTableError::from(DbError::NoDbConnected);
            return Err(TokenResolutionError::from(missing));
        };
        let table = credentials.rows()?;
        purge_server_oauth_credentials(&table, &self.cipher, &*self.caches, server_id).await
    }
}
