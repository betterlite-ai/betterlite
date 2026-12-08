use crate::mcp::upstream_auth::Headers;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_db::mcp_user_credentials::list_user_oauth_credentials;
use betterlite_db::mcp_user_credentials::rows::CredentialRows;
use betterlite_db::oauth_token_resolution::ports::PrefetchedCredentials;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::server_record::MCPServer;
use secrecy::{ExposeSecret as _, SecretString};
use std::future::Future;

// The caller binds resolve_user_access_token's server, user and optional prefetched map into this future.
pub async fn user_oauth_headers<Resolve>(
    server: &MCPServer,
    resolve: Option<Resolve>,
) -> Option<Headers>
where
    Resolve: Future<Output = Option<SecretString>>,
{
    if server.fields.auth_type != Some(MCPAuth::Oauth2) {
        return None;
    }
    let token = resolve?.await?;
    Some(Headers::from([(
        "Authorization".to_owned(),
        SecretString::from(format!("Bearer {}", token.expose_secret())),
    )]))
}

pub async fn prefetch<Rows>(
    rows: Option<&Rows>,
    cipher: &DbCipher,
    user: Option<&str>,
) -> PrefetchedCredentials
where
    Rows: CredentialRows,
{
    let Some(id) = user else {
        return PrefetchedCredentials::new();
    };
    let Some(database) = rows else {
        tracing::warn!("Failed to prefetch MCP OAuth credentials: database is unavailable");
        return PrefetchedCredentials::new();
    };
    match list_user_oauth_credentials(database, cipher, id).await {
        Ok(credentials) => credentials
            .into_iter()
            .filter_map(|credential| {
                credential
                    .server_id
                    .clone()
                    .map(|server| (server, credential))
            })
            .collect(),
        Err(_error) => {
            tracing::warn!("Failed to prefetch MCP OAuth credentials");
            PrefetchedCredentials::new()
        }
    }
}
