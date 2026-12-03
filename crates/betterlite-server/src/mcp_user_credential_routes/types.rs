use betterlite_db::mcp_user_credentials::types::CredentialType;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

// LiteLLM's MCPUserCredentialRequest; credential is a secret, so the type carries no Debug at all
#[derive(Deserialize)]
pub struct MCPUserCredentialRequest {
    pub(crate) credential: SecretString,
    #[serde(default = "default_save")]
    pub(crate) save: bool,
}

// pydantic's save: bool = True, which serde needs a named default for
const fn default_save() -> bool {
    true
}

#[derive(Debug, Serialize)]
pub struct MCPUserCredentialResponse {
    pub server_id: String,
    pub has_credential: bool,
}

// LiteLLM's MCPOAuthUserCredentialRequest; both tokens are secrets, so no Debug here either
#[derive(Deserialize)]
pub struct MCPOAuthUserCredentialRequest {
    pub access_token: SecretString,
    pub refresh_token: Option<SecretString>,
    pub expires_in: Option<i64>,
    pub scopes: Option<Vec<String>>,
}

// LiteLLM's MCPOAuthUserCredentialStatus: an absent time serializes as null, not as a missing key
#[derive(Debug, Serialize)]
pub struct MCPOAuthUserCredentialStatus {
    pub server_id: String,
    pub has_credential: bool,
    pub expires_at: Option<String>,
    pub is_expired: bool,
    pub connected_at: Option<String>,
}

// LiteLLM's MCPUserCredentialListItem: the per-user connection list entry, names blanked by visibility
#[derive(Debug, Serialize)]
pub struct MCPUserCredentialListItem {
    pub server_id: String,
    pub server_name: Option<String>,
    pub alias: Option<String>,
    pub credential_type: CredentialType,
    pub has_credential: bool,
    pub expires_at: Option<String>,
    pub connected_at: Option<String>,
}
