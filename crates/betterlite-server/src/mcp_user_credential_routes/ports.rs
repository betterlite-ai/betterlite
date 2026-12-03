use std::error::Error as StdError;
use std::future::Future;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_user_credentials::types::{
    CredentialError, McpUserCredentialListItem, OAuthCredentialPayload, StoreOAuthCredential,
};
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
pub trait ByokCredentialInvalidation: Send + Sync {
    fn invalidate(&self, user_id: &str, server_id: &str) -> impl Future<Output = ()> + Send;
}

// B4715's invalidate_user_token_cache behind one call: the discovery lists, the v2 store and the legacy cache
pub trait OAuthTokenCache: Send + Sync {
    fn invalidate(&self, user_id: &str, server_id: &str) -> impl Future<Output = ()> + Send;
}

// B4711's get_mcp_servers: one batched read for every server the caller's credentials name
#[async_trait]
pub trait ServerBatchRead: Send + Sync {
    async fn get_mcp_servers(
        &self,
        server_ids: &[String],
    ) -> Result<Vec<McpServerTable>, McpTableError>;
}

// B10127's build_effective_auth_contexts plus B6591's get_allowed_mcp_servers, the allowed set route 6 keeps
pub trait CredentialServerSources: Send + Sync {
    type Error: StdError + Send + Sync + 'static;

    fn effective_auth_contexts(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, Self::Error>> + Send;

    fn allowed_server_ids(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<String>, Self::Error>> + Send;
}
