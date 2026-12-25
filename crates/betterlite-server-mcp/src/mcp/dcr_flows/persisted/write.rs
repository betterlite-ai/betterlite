use betterlite_db::mcp_stored_contracts::secret::StoredSecret;
use betterlite_db::mcp_stored_contracts::{MCPCredentials, MCPTokenEndpointAuthMethod};
use betterlite_mcp::server_build::Decryptor;
use betterlite_mcp::server_record::{MCPServer, OAuth2Flow, SecretCredential};
use betterlite_models::decisions::Json;
use tracing::warn;

use super::{PersistOutcome, RegistrationResponse, registration_from_json, reuse_persisted_client};
use crate::mcp::dcr_flows::{ClientStore, DcrUpdate, DcrUpdateOutcome, ServerRow};

// _persist_dcr_client_registration: the client's one home, the server row or else the server-scoped store.
pub async fn persist_registration<Store, Crypt>(
    store: &Store,
    decryptor: &Crypt,
    server: &mut MCPServer,
    registration_response: &Json,
    current_redirect_uri: &str,
) -> PersistOutcome
where
    Store: ClientStore,
    Crypt: Decryptor,
{
    if server.is_client_forwarded_token() {
        return PersistOutcome::Skipped;
    }
    let Some(registration) = registration_from_json(registration_response) else {
        warn!(
            "register_client_with_server: DCR response has no usable client_id for server_id={}; client registration not persisted",
            server.fields.server_id
        );
        return PersistOutcome::Failed;
    };
    if reuse_persisted_client(store, decryptor, server, Some(current_redirect_uri)).await {
        return PersistOutcome::Reused;
    }
    let credentials = dcr_credentials(&registration, current_redirect_uri);
    write_registration(store, server, registration, credentials).await
}

async fn write_registration<Store>(
    store: &Store,
    server: &mut MCPServer,
    registration: RegistrationResponse,
    credentials: MCPCredentials,
) -> PersistOutcome
where
    Store: ClientStore,
{
    let token_url = server
        .fields
        .token_url
        .clone()
        .filter(|url| !url.is_empty());
    let update = DcrUpdate {
        server_id: server.fields.server_id.clone(),
        credentials: credentials.clone(),
        oauth2_flow: OAuth2Flow::AuthorizationCode,
        token_url,
    };
    match store.update_server_credentials(update).await {
        Ok(DcrUpdateOutcome::Updated(row)) => refreshed(store, *row).await,
        Ok(DcrUpdateOutcome::NotFound | DcrUpdateOutcome::IdentifierConflict) => {
            overlay_in_memory(store, server, registration, credentials).await
        }
        Err(error) => {
            warn!(
                "register_client_with_server: failed to persist DCR client registration for server_id={}: {error}",
                server.fields.server_id
            );
            PersistOutcome::Failed
        }
    }
}

async fn refreshed<Store>(store: &Store, row: ServerRow) -> PersistOutcome
where
    Store: ClientStore,
{
    match store.refresh_registry(row).await {
        Ok(()) => PersistOutcome::Persisted,
        Err(error) => {
            warn!(
                "register_client_with_server: failed to persist DCR client registration because the registry refresh failed: {error}"
            );
            PersistOutcome::Failed
        }
    }
}

async fn overlay_in_memory<Store>(
    store: &Store,
    server: &mut MCPServer,
    registration: RegistrationResponse,
    credentials: MCPCredentials,
) -> PersistOutcome
where
    Store: ClientStore,
{
    let store_failure = if store.is_config_declared(&server.fields.server_id) {
        store
            .upsert_store_client(&server.fields.server_id, &credentials)
            .await
            .err()
    } else {
        None
    };
    if let Some(error) = store_failure {
        warn!(
            "register_client_with_server: failed to persist DCR client registration for server_id={}: {error}",
            server.fields.server_id
        );
        return PersistOutcome::Failed;
    }
    server.fields.client_id = Some(registration.client_id);
    server.fields.client_secret = registration
        .client_secret
        .map(|secret| SecretCredential(StoredSecret(secret)));
    server.fields.token_endpoint_auth_method =
        stored_auth_method(registration.token_endpoint_auth_method.as_deref());
    PersistOutcome::Persisted
}

fn stored_auth_method(raw: Option<&str>) -> Option<MCPTokenEndpointAuthMethod> {
    match raw {
        Some("client_secret_basic") => Some(MCPTokenEndpointAuthMethod::ClientSecretBasic),
        Some(_) | None => None,
    }
}

fn dcr_credentials(
    registration: &RegistrationResponse,
    current_redirect_uri: &str,
) -> MCPCredentials {
    MCPCredentials {
        auth_value: None,
        client_id: Some(Some(registration.client_id.clone())),
        client_secret: Some(registration.client_secret.clone().map(StoredSecret)),
        scopes: None,
        aws_access_key_id: None,
        aws_secret_access_key: None,
        aws_session_token: None,
        aws_region_name: None,
        aws_service_name: None,
        aws_role_name: None,
        aws_session_name: None,
        audience: None,
        token_exchange_endpoint: None,
        subject_token_type: None,
        id_jag_resource_token_endpoint: None,
        id_jag_resource: None,
        upstream_resource: None,
        upstream_token_header: None,
        client_private_key: None,
        client_private_key_id: None,
        client_assertion_signing_alg: None,
        token_endpoint_auth_method: Some(stored_auth_method(
            registration.token_endpoint_auth_method.as_deref(),
        )),
        redirect_uris: Some(Some(vec![current_redirect_uri.to_owned()])),
        token_exchange_profile: None,
    }
}

mod tests;
