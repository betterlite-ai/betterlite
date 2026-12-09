use async_trait::async_trait;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_user_credentials::types::{
    CredentialError, McpUserCredentialListItem, OAuthCredentialPayload, StoreOAuthCredential,
};
use betterlite_db::oauth_token_resolution::{UserTokenCaches, invalidate_user_token_cache};
use betterlite_mcp::byok_token_exchange::ports::{ByokCredentialSink, SinkError};
use secrecy::SecretString;

// B4713's credential store as these routes read and write it; the mount task delegates each call one to one
#[async_trait]
pub trait UserCredentialStore: Send + Sync {
    async fn store_byok(
        &self,
        user_id: &str,
        server_id: &str,
        credential: &SecretString,
    ) -> Result<(), CredentialError>;

    async fn store_oauth(&self, request: &StoreOAuthCredential<'_>) -> Result<(), CredentialError>;

    async fn get_oauth(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<Option<OAuthCredentialPayload>, CredentialError>;

    async fn delete(&self, user_id: &str, server_id: &str) -> Result<(), CredentialError>;

    async fn list_user_oauth(
        &self,
        user_id: &str,
    ) -> Result<Vec<OAuthCredentialPayload>, CredentialError>;

    async fn list_server_credentials(
        &self,
        server_id: &str,
    ) -> Result<Vec<McpUserCredentialListItem>, CredentialError>;
}

// LiteLLM's _invalidate_byok_cred_cache: B5121 drops the local entry, B878 publishes the key to its peers
#[async_trait]
pub trait ByokCredentialInvalidation: Send + Sync {
    async fn invalidate(&self, user_id: &str, server_id: &str) -> Result<(), SinkError>;
}

#[async_trait]
impl<Sink> ByokCredentialInvalidation for Sink
where
    Sink: ByokCredentialSink,
{
    async fn invalidate(&self, user_id: &str, server_id: &str) -> Result<(), SinkError> {
        self.invalidate_cache(user_id, server_id).await
    }
}

// B4715's invalidate_user_token_cache behind an object-safe call: the state holds the UserTokenCaches implementation
#[async_trait]
pub trait OAuthTokenCache: Send + Sync {
    async fn invalidate(&self, user_id: &str, server_id: &str);
}

#[async_trait]
impl<Caches> OAuthTokenCache for Caches
where
    Caches: UserTokenCaches,
{
    async fn invalidate(&self, user_id: &str, server_id: &str) {
        invalidate_user_token_cache(self, user_id, server_id).await;
    }
}

// B4711's get_mcp_servers: one batched read for every server the caller's credentials name
#[async_trait]
pub trait ServerBatchRead: Send + Sync {
    async fn get_mcp_servers(
        &self,
        server_ids: &[String],
    ) -> Result<Vec<McpServerTable>, McpTableError>;
}
