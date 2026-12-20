use crate::mcp::ops_auth::byok::{ByokChecks, ByokError, CredentialRead, Lookup};
use crate::mcp::ops_auth::oauth::{prefetch, user_oauth_headers};
use crate::mcp::ops_auth::{PreparedHeaders, ServerAuth};
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_db::mcp_user_credentials::rows::CredentialRows;
use betterlite_db::oauth_token_resolution::ports::PrefetchedCredentials;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::credential_contracts::errors::CredError;
use betterlite_mcp::outbound_credentials::adapter::to_server_spec;
use betterlite_mcp::server_record::MCPServer;
use secrecy::SecretString;
use std::future::Future;

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error(transparent)]
    Spec(#[from] CredError),
    #[error(transparent)]
    Byok(#[from] ByokError),
}

pub trait Credentials: Sync {
    type Prefetched: Send + Sync;
    fn prefetch(
        &self,
        servers: &[MCPServer],
        auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Self::Prefetched> + Send;
    fn resolve(
        &self,
        server: &MCPServer,
        auth: Option<&UserAPIKeyAuth>,
        prefetched: &Self::Prefetched,
        headers: &mut PreparedHeaders,
    ) -> impl Future<Output = Result<(), CredentialError>> + Send;
}

pub struct StoredCredentials<'store, Rows, Store, Resolve> {
    pub rows: Option<&'store Rows>,
    pub cipher: &'store DbCipher,
    pub byok: ByokChecks<'store, Store>,
    pub resolve: Resolve,
}

impl<Rows, Store, Resolve, Pending> Credentials for StoredCredentials<'_, Rows, Store, Resolve>
where
    Rows: CredentialRows,
    Store: CredentialRead,
    Resolve: Fn(MCPServer, Option<UserAPIKeyAuth>, PrefetchedCredentials) -> Pending + Sync,
    Pending: Future<Output = Option<SecretString>> + Send,
{
    type Prefetched = PrefetchedCredentials;
    async fn prefetch(
        &self,
        servers: &[MCPServer],
        auth: Option<&UserAPIKeyAuth>,
    ) -> PrefetchedCredentials {
        if !servers
            .iter()
            .any(|server| server.fields.auth_type == Some(MCPAuth::Oauth2))
        {
            return PrefetchedCredentials::new();
        }
        prefetch(
            self.rows,
            self.cipher,
            auth.and_then(|caller| key_identity(caller).user_id),
        )
        .await
    }

    async fn resolve(
        &self,
        server: &MCPServer,
        auth: Option<&UserAPIKeyAuth>,
        prefetched: &PrefetchedCredentials,
        headers: &mut PreparedHeaders,
    ) -> Result<(), CredentialError> {
        let oauth = server.fields.auth_type == Some(MCPAuth::Oauth2);
        let prefer_stored = server.needs_user_oauth_token() && auth.is_some();
        if to_server_spec(server)?.is_none()
            && oauth
            && auth.is_some()
            && (prefer_stored || headers.extra.is_none())
        {
            let pending = (self.resolve)(server.clone(), auth.cloned(), prefetched.clone());
            if let Some(resolved) = user_oauth_headers(server, Some(pending)).await {
                headers.extra = Some(resolved);
            }
        }
        if server.fields.is_byok && !oauth && headers.auth.is_none() {
            match self
                .byok
                .lookup(server, auth.and_then(|caller| key_identity(caller).user_id))
                .await?
            {
                Lookup::Credential(Some(token)) => headers.auth = Some(ServerAuth::Token(token)),
                Lookup::NotRequired
                | Lookup::IdentityMissing
                | Lookup::Unavailable
                | Lookup::Credential(None) => {}
            }
        }
        Ok(())
    }
}
