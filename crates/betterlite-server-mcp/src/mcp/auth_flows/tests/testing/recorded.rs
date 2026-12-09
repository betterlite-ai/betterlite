use secrecy::ExposeSecret as _;

use crate::mcp::auth_flows::TokenWrite;

#[derive(Clone, Default)]
pub(crate) struct StoredCall {
    pub(crate) server_id: String,
    pub(crate) user_id: String,
    pub(crate) access_token: String,
    pub(crate) refresh_token: Option<String>,
    pub(crate) expires_in: Option<i64>,
    pub(crate) scopes: Option<Vec<String>>,
    pub(crate) proof: Option<String>,
}

impl StoredCall {
    pub(crate) fn of(write: &TokenWrite<'_>) -> Self {
        let token = write.token;
        Self {
            server_id: write.server.fields.server_id.clone(),
            user_id: write.user_id.to_owned(),
            access_token: token.access_token.expose_secret().to_owned(),
            refresh_token: token
                .refresh_token
                .map(|secret| secret.expose_secret().to_owned()),
            expires_in: token.expires_in,
            scopes: token.scopes.clone(),
            proof: write.identity_binding_proof.map(str::to_owned),
        }
    }
}
