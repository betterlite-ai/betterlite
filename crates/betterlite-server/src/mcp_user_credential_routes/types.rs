use betterlite_db::mcp_user_credentials::types::CredentialType;
use secrecy::SecretString;
use serde::Serialize;

// LiteLLM's MCPUserCredentialRequest; credential is a secret, so the type carries no Debug at all
pub struct MCPUserCredentialRequest {
    pub(crate) credential: SecretString,
    pub(crate) save: bool,
}

#[derive(Debug, Serialize)]
pub struct MCPUserCredentialResponse {
    pub server_id: String,
    pub has_credential: bool,
}

// LiteLLM's MCPOAuthUserCredentialRequest; both tokens are secrets, so no Debug here either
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

impl MCPOAuthUserCredentialStatus {
    pub(crate) fn disconnected(server_id: &str) -> Self {
        Self {
            server_id: server_id.to_owned(),
            has_credential: false,
            expires_at: None,
            is_expired: false,
            connected_at: None,
        }
    }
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
