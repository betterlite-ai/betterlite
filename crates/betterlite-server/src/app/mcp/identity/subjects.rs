mod tests;

use std::sync::Arc;

use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_db::mcp_user_credentials::store::get_user_oauth_credential;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_mcp::client::tools::result::http_status_message;
use betterlite_mcp::oauth_identity_binding::{
    CredentialReadError, JsonGet, JsonGetError, StoredOAuthCredential, UserCredentialStore,
};
use http::Method;
use http::header::HeaderMap;
use url::Url;

use crate::app::mcp::core::credential_table::CredentialTable;
use crate::app::mcp::oauth_flows::upstream::UpstreamOauthClient;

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
