use betterlite_db::mcp_user_credentials::rows::CredentialRows;
use betterlite_db::mcp_user_credentials::store::get_user_credential;
use betterlite_db::mcp_user_credentials::types::CredentialError;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::credential_contracts::byok_cache::ByokCredentialCache;
use betterlite_mcp::oauth_resource::challenge::byok_www_authenticate;
use betterlite_mcp::server_record::MCPServer;
use secrecy::SecretString;
use serde::Serialize;
use std::future::Future;

pub trait CredentialRead: Send + Sync {
    fn credential(
        &self,
        user: &str,
        server: &str,
    ) -> impl Future<Output = Result<Option<SecretString>, CredentialError>> + Send;
}

pub struct DatabaseRead<'db, Rows> {
    pub rows: &'db Rows,
    pub cipher: &'db DbCipher,
}

impl<Rows: CredentialRows> CredentialRead for DatabaseRead<'_, Rows> {
    async fn credential(
        &self,
        user: &str,
        server: &str,
    ) -> Result<Option<SecretString>, CredentialError> {
        get_user_credential(self.rows, self.cipher, user, server).await
    }
}

#[derive(Debug, Serialize)]
pub struct ChallengeDetail {
    pub error: &'static str,
    pub server_id: String,
    pub server_name: String,
    pub message: &'static str,
}

#[derive(Debug, thiserror::Error)]
pub enum ByokError {
    #[error(transparent)]
    Store(#[from] CredentialError),
    #[error("{detail:?}")]
    Challenge {
        status: u16,
        detail: ChallengeDetail,
        www_authenticate: Option<String>,
    },
}

pub struct ByokChecks<'deps, Store> {
    pub database: Option<&'deps Store>,
    pub cache: &'deps ByokCredentialCache,
    pub proxy_base_url: &'deps str,
    pub root_path: &'deps str,
}

impl<Store: CredentialRead> ByokChecks<'_, Store> {
    pub async fn get(
        &self,
        server: &MCPServer,
        user: Option<&str>,
    ) -> Result<Option<SecretString>, ByokError> {
        match self.lookup(server, user).await? {
            Lookup::Credential(value) => Ok(value),
            Lookup::NotRequired | Lookup::IdentityMissing | Lookup::Unavailable => Ok(None),
        }
    }

    pub async fn check(&self, server: &MCPServer, user: Option<&str>) -> Result<(), ByokError> {
        let failure = match self.lookup(server, user).await? {
            Lookup::NotRequired | Lookup::Credential(Some(_)) => return Ok(()),
            Lookup::IdentityMissing => Failure::Identity,
            Lookup::Unavailable => Failure::Database,
            Lookup::Credential(None) => Failure::Credential,
        };
        Err(self.challenge(server, failure))
    }

    async fn lookup(&self, server: &MCPServer, user: Option<&str>) -> Result<Lookup, ByokError> {
        if !server.fields.is_byok {
            return Ok(Lookup::NotRequired);
        }
        let Some(id) = user else {
            return Ok(Lookup::IdentityMissing);
        };
        let server_id = &server.fields.server_id;
        if let Some(hit) = self.cache.get_cached_byok_credential(id, server_id) {
            return Ok(Lookup::Credential(hit.credential));
        }
        let Some(database) = self.database else {
            return Ok(Lookup::Unavailable);
        };
        let credential = database.credential(id, server_id).await?;
        self.cache
            .cache_byok_credential(id, server_id, credential.clone());
        Ok(Lookup::Credential(credential))
    }

    fn challenge(&self, server: &MCPServer, failure: Failure) -> ByokError {
        let (status, error, message) = match failure {
            Failure::Identity => (
                401,
                "byok_auth_required",
                "User identity is required for BYOK servers",
            ),
            Failure::Credential => (
                401,
                "byok_auth_required",
                "No stored credential found for this BYOK server. Complete the OAuth authorization flow to provide your API key.",
            ),
            Failure::Database => (
                503,
                "byok_auth_unavailable",
                "BYOK credential check requires a database connection.",
            ),
        };
        ByokError::Challenge {
            status,
            detail: ChallengeDetail {
                error,
                server_id: server.fields.server_id.clone(),
                server_name: server
                    .fields
                    .server_name
                    .as_ref()
                    .unwrap_or(&server.fields.name)
                    .clone(),
                message,
            },
            www_authenticate: (status == 401)
                .then(|| byok_www_authenticate(self.proxy_base_url, self.root_path)),
        }
    }
}

enum Failure {
    Identity,
    Credential,
    Database,
}

enum Lookup {
    NotRequired,
    IdentityMissing,
    Unavailable,
    Credential(Option<SecretString>),
}
