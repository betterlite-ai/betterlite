pub mod settings;
pub mod subjects;
mod tests;

use std::sync::Arc;

use betterlite_auth::oauth_tokens::transport::TOKEN_INFO_TIMEOUT;
use betterlite_config::types::Config;
use betterlite_mcp::oauth_identity_binding::jwks::IssuerJwks;
use chrono::Utc;

use self::settings::IdentitySettings;
use self::subjects::StoredCredentials;
use crate::app::mcp::core::McpCore;
use crate::app::mcp::oauth_flows::upstream::UpstreamOauthClient;
use crate::state::shared::Shared;

// MCPRequestHandler's globals as one value per process, which the OAuth and route wiring borrow
pub struct McpIdentity {
    pub settings: IdentitySettings,
    // built once, so its JWKS cache spans every identity binding check
    pub issuer_jwks: Arc<IssuerJwks<UpstreamOauthClient>>,
    pub credentials: Arc<StoredCredentials>,
}

impl McpIdentity {
    #[must_use]
    pub fn build(core: &McpCore, config: &Config, shared: &Shared) -> Self {
        Self {
            settings: IdentitySettings::new(&core.settings, config),
            issuer_jwks: Arc::new(IssuerJwks::new(
                UpstreamOauthClient {
                    client: shared.http.clone(),
                    // the Oauth2Check client's default timeout
                    deadline: TOKEN_INFO_TIMEOUT,
                },
                Arc::new(Utc::now),
            )),
            credentials: Arc::new(StoredCredentials {
                table: core.credentials.clone(),
            }),
        }
    }
}
