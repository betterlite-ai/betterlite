mod tests;

use std::sync::{Arc, Weak};

use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::UserLookupRequest;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_db::mcp_user_credentials::store::get_user_oauth_credential;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_mcp::client::tools::result::http_status_message;
use betterlite_mcp::oauth_identity_binding::{
    ActiveUserEmail, CredentialReadError, JsonGet, JsonGetError, StoredOAuthCredential,
    UserCredentialStore,
};
use betterlite_server_management::cli_team_grants::records::CliSsoTeamDetail;
use betterlite_server_mcp::mcp::active_subjects::live_store::LiveSubjectStore;
use betterlite_server_mcp::mcp::active_subjects::user_reload::ActiveUserLoad as _;
use betterlite_server_mcp::mcp::active_subjects::{
    ActiveSubjects, IdentityLookup, SubjectReadError, SubjectStore, UserRowSource,
};
use betterlite_server_mcp::mcp::outbound_credentials::WallClock;
use chrono::{DateTime, Utc};
use http::Method;
use http::header::HeaderMap;
use url::Url;

use crate::app::mcp::core::credential_table::CredentialTable;
use crate::app::mcp::oauth_flows::upstream::UpstreamOauthClient;
use crate::state::ServerState;
use crate::state::auth_key_lookup::{Composed, Slot as KeySlot};

// _fetch_issuer_jwks and _discover_jwks_url: an Oauth2Check GET, raise_for_status, then response.json()
impl JsonGet for UpstreamOauthClient {
    async fn get_json(&self, url: &str) -> Result<JsonValue, JsonGetError> {
        let target = Url::parse(url).map_err(|error| JsonGetError {
            message: error.to_string(),
        })?;
        let answered = self
            .send(Method::GET, target, HeaderMap::new(), RequestBody::Empty)
            .await
            .map_err(|error| JsonGetError {
                message: error.to_string(),
            })?;
        if !(200..300).contains(&answered.status) {
            return Err(JsonGetError {
                message: http_status_message(answered.status, Some(url)),
            });
        }
        serde_json::from_slice(&answered.body).map_err(|error| JsonGetError {
            message: error.to_string(),
        })
    }
}

// _load_stored_refresh_token's read: get_user_oauth_credential with its decryption, and no database is no credential
pub struct StoredCredentials {
    pub table: Option<Arc<CredentialTable>>,
}

impl UserCredentialStore for StoredCredentials {
    async fn oauth_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<Option<StoredOAuthCredential>, CredentialReadError> {
        let Some(table) = &self.table else {
            return Ok(None);
        };
        let rows = table.rows().map_err(|error| CredentialReadError {
            message: error.to_string(),
        })?;
        let payload = get_user_oauth_credential(&rows, &table.cipher, user_id, server_id)
            .await
            .map_err(|error| CredentialReadError {
                message: error.to_string(),
            })?;
        Ok(payload.map(|credential| StoredOAuthCredential {
            refresh_token: credential.refresh_token,
            identity_binding_proof: credential.identity_binding_proof,
        }))
    }
}

// B4658's LiveSubjectStore over the server's auth slots, which install on first use, so each read builds the store from them
#[derive(Clone)]
pub struct ServerSubjects {
    // weak, since the MCP state lives inside the server state it reads
    pub state: Weak<ServerState>,
    pub database: Option<Arc<PostgresStore>>,
    pub clock: Arc<dyn WallClock>,
}

// the server and its key lookup composition, installed on first use; None once the server is gone or nothing installed
pub(crate) async fn installed_keys(
    server: &Weak<ServerState>,
) -> Option<(Arc<ServerState>, Arc<Composed>)> {
    let state = server.upgrade()?;
    KeySlot::install(&state).await?;
    let composed = KeySlot::composed(&state.auth_key_lookup)?;
    Some((state, composed))
}

// get_object_permission through the source the key lookup composes, so every MCP read shares its cache; nothing installed is no prisma client
pub(crate) async fn key_permission(
    server: &Weak<ServerState>,
    object_permission_id: &str,
    check_db_only: bool,
) -> Result<Option<LiteLLMObjectPermissionTable>, PermissionError> {
    let installed = installed_keys(server).await;
    let Some(permissions) =
        installed.and_then(|(_server, composed)| composed.lookups.permissions.clone())
    else {
        return Err(PermissionError::NoDatabase);
    };
    permissions
        .permission(object_permission_id, check_db_only)
        .await
}

// get_user_object without upsert over the key path's user lookup; get_user_object without a prisma client raises
pub(crate) async fn user_row(
    server: &Weak<ServerState>,
    user_id: &str,
    check_db_only: bool,
) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
    let installed = server.upgrade().and_then(|state| {
        let tasks = &state.auth_key_lookup.tasks;
        state.auth_key_validation.user_lookup(&state, Some(tasks))
    });
    let users = installed.ok_or(UserLookupError::NoDatabase)?;
    let request = UserLookupRequest {
        user_id: Some(user_id),
        sso_user_id: None,
        user_email: None,
        user_id_upsert: false,
        check_db_only: Some(check_db_only),
    };
    users.get_user_object(request).await
}

impl ServerSubjects {
    async fn live(&self) -> Option<LiveSubjectStore> {
        let (state, composed) = installed_keys(&self.state).await?;
        let tasks = &state.auth_key_lookup.tasks;
        Some(LiveSubjectStore {
            key_lookups: Arc::clone(&composed.lookups),
            user_lookup: state.auth_key_validation.user_lookup(&state, Some(tasks))?,
            identities: state.identity_store.store()?,
            database: self.database.clone(),
            clock: Arc::clone(&self.clock),
        })
    }
}

impl SubjectStore for ServerSubjects {
    fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    fn has_database(&self) -> bool {
        self.database.is_some()
    }

    async fn key_by_hash(&self, key_hash: &str) -> Result<UserAPIKeyAuth, SubjectReadError> {
        let store = self.live().await.ok_or(SubjectReadError::Unavailable)?;
        store.key_by_hash(key_hash).await
    }

    async fn user_by_id(
        &self,
        user_id: &str,
        source: UserRowSource,
    ) -> Result<Option<LiteLLMUserTable>, SubjectReadError> {
        let store = self.live().await.ok_or(SubjectReadError::Unavailable)?;
        store.user_by_id(user_id, source).await
    }

    async fn identity_by_hash(&self, key_hash: &str) -> IdentityLookup {
        let Some(store) = self.live().await else {
            return IdentityLookup::Faulted;
        };
        store.identity_by_hash(key_hash).await
    }

    async fn team_details(&self, teams: &[String]) -> Option<Vec<CliSsoTeamDetail>> {
        let store = self.live().await?;
        store.team_details(teams).await
    }
}

// caller_principal_loader's user_email; the orphan rule keeps this impl off ActiveSubjects itself
pub struct SubjectEmails {
    pub subjects: Arc<ActiveSubjects<ServerSubjects>>,
}

impl ActiveUserEmail for SubjectEmails {
    async fn active_user_email(&self, user_id: &str) -> Option<String> {
        let user = self
            .subjects
            .load_active_user(user_id, UserRowSource::Cache)
            .await
            .ok()?;
        user.user_email
    }
}
