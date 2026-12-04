use betterlite_mcp::server_record::MCPServer;
use secrecy::ExposeSecret as _;

use crate::mcp::auth_flows::StoredToken;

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
    pub(crate) fn of(
        server: &MCPServer,
        token: &StoredToken<'_>,
        user_id: &str,
        proof: Option<&str>,
    ) -> Self {
        Self {
            server_id: server.fields.server_id.clone(),
            user_id: user_id.to_owned(),
            access_token: token.access_token.expose_secret().to_owned(),
            refresh_token: token
                .refresh_token
                .map(|secret| secret.expose_secret().to_owned()),
            expires_in: token.expires_in,
            scopes: token.scopes.clone(),
            proof: proof.map(str::to_owned),
        }
    }
}
