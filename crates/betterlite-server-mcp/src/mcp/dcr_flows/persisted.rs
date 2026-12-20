use std::future::Future;

use betterlite_db::mcp_stored_contracts::MCPTokenEndpointAuthMethod;
use betterlite_db::mcp_stored_contracts::secret::StoredSecret;
use betterlite_mcp::dcr_hydration::{
    PersistedDcrCredentials, parse_persisted_credentials, redirect_uri_not_registered,
};
use betterlite_mcp::server_build::Decryptor;
use betterlite_mcp::server_record::{MCPServer, SecretCredential};
use betterlite_models::decisions::Json;
use secrecy::SecretString;
use tracing::{debug, warn};

use super::{ClientStore, ServerRow, StoreFailure};

pub mod write;

// _DcrClientRegistration: the RFC 7591 members the gateway keeps; every other member is ignored.
#[derive(Clone, Debug)]
pub struct RegistrationResponse {
    pub client_id: String,
    pub client_secret: Option<SecretString>,
    pub token_endpoint_auth_method: Option<String>,
}

// DcrRegistrationPersistenceResult
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PersistOutcome {
    Persisted,
    Reused,
    Skipped,
    Failed,
}

// _DcrClientRegistration: a string client_id, with optional string client_secret and method.
#[must_use]
pub fn registration_from_json(value: &Json) -> Option<RegistrationResponse> {
    let Json::Object(fields) = value else {
        return None;
    };
    let Some(Json::Text(raw_client_id)) = fields.get("client_id") else {
        return None;
    };
    let client_secret = match optional_text(fields.get("client_secret")) {
        Member::Absent => None,
        Member::Text(text) => Some(SecretString::from(text)),
        Member::Invalid => return None,
    };
    let token_endpoint_auth_method = match optional_text(fields.get("token_endpoint_auth_method")) {
        Member::Absent => None,
        Member::Text(text) => Some(text),
        Member::Invalid => return None,
    };
    Some(RegistrationResponse {
        client_id: raw_client_id.clone(),
        client_secret,
        token_endpoint_auth_method,
    })
}

enum Member {
    Absent,
    Text(String),
    Invalid,
}

fn optional_text(value: Option<&Json>) -> Member {
    match value {
        None | Some(Json::Null) => Member::Absent,
        Some(Json::Text(text)) => Member::Text(text.clone()),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => Member::Invalid,
    }
}

fn has_client_id(credentials: &PersistedDcrCredentials) -> bool {
    credentials
        .client_id
        .as_deref()
        .is_some_and(|client_id| !client_id.is_empty())
}

// A store read is best effort: a failure is logged and reads as no value at all.
async fn read_or_log<T, Read>(server_id: &str, what: &str, read: Read) -> Option<Option<T>>
where
    T: Send,
    Read: Future<Output = Result<Option<T>, StoreFailure>> + Send,
{
    match read.await {
        Ok(value) => Some(value),
        Err(error) => {
            debug!(
                "register_client_with_server: failed to read {what} for server_id={server_id}: {error}"
            );
            None
        }
    }
}

// _apply_persisted_dcr_credentials: decrypt the client id, refuse an empty one, then set the client.
#[must_use]
pub fn apply_persisted<Crypt>(
    server: &mut MCPServer,
    credentials: &PersistedDcrCredentials,
    decryptor: &Crypt,
) -> bool
where
    Crypt: Decryptor,
{
    let decrypted = credentials
        .client_id
        .as_deref()
        .map(|value| decryptor.decrypt(value, "client_id"))
        .filter(|value| !value.is_empty());
    let Some(client_id) = decrypted else {
        return false;
    };
    server.fields.client_id = Some(client_id);
    server.fields.client_secret = credentials
        .client_secret
        .as_deref()
        .map(|value| decryptor.decrypt(value, "client_secret"))
        .map(|secret| SecretCredential(StoredSecret(SecretString::from(secret))));
    server.fields.token_endpoint_auth_method = credentials
        .token_endpoint_auth_method
        .as_deref()
        .and_then(|text| text.parse::<MCPTokenEndpointAuthMethod>().ok());
    true
}

// _load_store_dcr_credentials: the server-scoped store of a config-declared server, best effort.
pub async fn load_store_credentials<Store>(
    store: &Store,
    server_id: &str,
) -> Option<PersistedDcrCredentials>
where
    Store: ClientStore,
{
    let blob = read_or_log(
        server_id,
        "stored DCR client",
        store.store_client(server_id),
    )
    .await?;
    let credentials = parse_persisted_credentials(blob.as_ref()?)?;
    has_client_id(&credentials).then_some(credentials)
}

pub async fn resolve_persisted_client<Store>(
    store: &Store,
    server_id: &str,
) -> (Option<ServerRow>, Option<PersistedDcrCredentials>)
where
    Store: ClientStore,
{
    let read = read_or_log(
        server_id,
        "persisted DCR client",
        store.server_row(server_id),
    )
    .await;
    let Some(fetched) = read else {
        return (None, None);
    };
    let Some(row) = fetched else {
        if store.is_config_declared(server_id) {
            return (None, load_store_credentials(store, server_id).await);
        }
        return (None, None);
    };
    let credentials = row
        .credentials
        .as_ref()
        .and_then(parse_persisted_credentials)
        .filter(has_client_id);
    (Some(row), credentials)
}

// _reuse_persisted_dcr_client_if_available: overlay a stored client the current callback still covers.
pub async fn reuse_persisted_client<Store, Crypt>(
    store: &Store,
    decryptor: &Crypt,
    server: &mut MCPServer,
    current_redirect_uri: Option<&str>,
) -> bool
where
    Store: ClientStore,
    Crypt: Decryptor,
{
    let (row, persisted) = resolve_persisted_client(store, &server.fields.server_id).await;
    let Some(credentials) = persisted else {
        return false;
    };
    if current_redirect_uri.is_some_and(|uri| redirect_uri_not_registered(&credentials, uri)) {
        debug!(
            "register_client_with_server: not reusing persisted DCR client for server_id={}; its registered redirect_uris={:?} do not include the current callback {current_redirect_uri:?}",
            server.fields.server_id, credentials.redirect_uris
        );
        return false;
    }
    if !apply_persisted(server, &credentials, decryptor) {
        return false;
    }
    let refreshed = match row {
        Some(server_row) => store.refresh_registry(server_row).await,
        None => Ok(()),
    };
    if let Err(error) = refreshed {
        warn!(
            "register_client_with_server: failed to refresh persisted DCR client registration for server_id={}: {error}",
            server.fields.server_id
        );
    }
    server
        .fields
        .client_id
        .as_deref()
        .is_some_and(|client_id| !client_id.is_empty())
}

// _persisted_dcr_redirect_uri_is_stale: a stored client bound to redirects that miss the current callback.
pub async fn redirect_uri_is_stale<Store>(
    store: &Store,
    server_id: &str,
    current_redirect_uri: &str,
) -> bool
where
    Store: ClientStore,
{
    let (_, persisted) = resolve_persisted_client(store, server_id).await;
    let Some(credentials) = persisted else {
        return false;
    };
    if !redirect_uri_not_registered(&credentials, current_redirect_uri) {
        return false;
    }
    warn!(
        "register_client_with_server: persisted DCR client for server_id={server_id} is registered with redirect_uris={:?} which do not include the current callback {current_redirect_uri} (proxy origin changed); registering a replacement client. Users previously signed in to this server will need to re-authenticate.",
        credentials.redirect_uris
    );
    true
}

mod tests;
