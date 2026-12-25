use super::error::RestAccessError;
use crate::outbound_credentials::adapter::to_server_spec;
use crate::registry::lookup::ServerLookups as _;
use crate::registry::servers::ServerRegistry;
use crate::server_record::MCPServer;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_db::mcp_user_credentials::types::OAuthCredentialPayload;
use betterlite_db::oauth_token_resolution::ports::PrefetchedCredentials;
use secrecy::ExposeSecret as _;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
mod tests;
pub mod token_server;

pub trait UserTokenReads: Send + Sync {
    fn stored_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = Result<Option<OAuthCredentialPayload>, RestAccessError>> + Send;
    fn user_credentials(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<Vec<(String, OAuthCredentialPayload)>, RestAccessError>> + Send;
    fn valid_token(
        &self,
        user_id: &str,
        server: &MCPServer,
        credential: Option<OAuthCredentialPayload>,
    ) -> impl Future<Output = Result<Option<OAuthCredentialPayload>, RestAccessError>> + Send;
}

pub fn is_v1_oauth2_server(server: Option<&MCPServer>) -> Result<bool, RestAccessError> {
    let Some(record) = server.filter(|record| record.fields.auth_type == Some(MCPAuth::Oauth2))
    else {
        return Ok(false);
    };
    to_server_spec(record)
        .map(|spec| spec.is_none())
        .map_err(|error| RestAccessError::Port(error.to_string()))
}

pub fn v1_oauth2_server_ids(
    registry: &ServerRegistry,
    ids: &[String],
) -> Result<BTreeSet<String>, RestAccessError> {
    let mut selected = BTreeSet::new();
    for id in ids {
        if is_v1_oauth2_server(registry.server_by_id(id, None))? {
            selected.insert(id.clone());
        }
    }
    Ok(selected)
}

pub async fn user_oauth_extra_headers<P>(
    port: &P,
    server: &MCPServer,
    user_id: Option<&str>,
    prefetched: Option<&PrefetchedCredentials>,
) -> Option<BTreeMap<String, String>>
where
    P: UserTokenReads,
{
    let user = user_id.filter(|id| !id.is_empty())?;
    let server_id = &server.fields.server_id;
    if server_id.is_empty() {
        return None;
    }
    match token_headers(port, server, user, prefetched).await {
        Ok(headers) => headers,
        Err(error) => {
            tracing::warn!(
                "_get_user_oauth_extra_headers: failed to retrieve credential for user={user} server={server_id}: {error}"
            );
            None
        }
    }
}

async fn token_headers<P>(
    port: &P,
    server: &MCPServer,
    user: &str,
    prefetched: Option<&PrefetchedCredentials>,
) -> Result<Option<BTreeMap<String, String>>, RestAccessError>
where
    P: UserTokenReads,
{
    if !is_v1_oauth2_server(Some(server))? {
        return Ok(None);
    }
    let credential = match prefetched {
        Some(credentials) => credentials.get(&server.fields.server_id).cloned(),
        None => {
            port.stored_credential(user, &server.fields.server_id)
                .await?
        }
    };
    let resolved = port.valid_token(user, server, credential).await?;
    let token = resolved
        .as_ref()
        .and_then(|payload| payload.access_token.as_ref())
        .filter(|value| !value.expose_secret().is_empty());
    Ok(token.map(|value| {
        BTreeMap::from([(
            "Authorization".to_owned(),
            format!("Bearer {}", value.expose_secret()),
        )])
    }))
}

pub async fn prefetch_user_oauth_creds<P>(port: &P, user_id: Option<&str>) -> PrefetchedCredentials
where
    P: UserTokenReads,
{
    let Some(user) = user_id.filter(|id| !id.is_empty()) else {
        return BTreeMap::new();
    };
    match port.user_credentials(user).await {
        Ok(credentials) => credentials.into_iter().collect(),
        Err(error) => {
            tracing::warn!(
                "_prefetch_user_oauth_creds: failed to prefetch for user={user}: {error}"
            );
            BTreeMap::new()
        }
    }
}
