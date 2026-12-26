mod tests;

use std::time::Duration;

use betterlite_config::types::Config;
use betterlite_mcp::credential_contracts::token_endpoint_auth::TokenEndpointAuthMethod;
use betterlite_mcp::oauth_resource::base_url::normalize_proxy_base_url;
use betterlite_server_mcp::mcp::outbound_credentials::sso_assertion_refresher::client_config::SsoClientConfig;
use secrecy::ExposeSecret as _;

// the MCP environment values LiteLLM reads on each call, read once from the loaded config and environment
pub struct McpSettings {
    pub server_name: String,
    pub server_description: String,
    pub prefix_separator: String,
    pub short_tool_prefix: bool,
    pub proxy_base_url: Option<String>,
    pub jwt_issuer: Option<String>,
    pub sso_client: Option<SsoClientConfig>,
    pub toolset_ttl_secs: u64,
}

impl McpSettings {
    #[must_use]
    pub fn new(config: &Config, management_ttl: f64) -> Self {
        let sections = &config.sections;
        let gateway = &sections.mcp_gateway_env;
        Self {
            server_name: gateway.server_name.clone(),
            server_description: gateway.server_description.clone(),
            prefix_separator: sections.mcp_env_values.prefix_separator.clone(),
            short_tool_prefix: gateway.short_tool_prefix,
            // normalized here once, so an invalid value logs its warning once per process
            proxy_base_url: sections
                .proxy_base_url
                .proxy_base_url
                .as_deref()
                .and_then(normalize_proxy_base_url),
            // LiteLLM tests `not os.getenv("JWT_ISSUER")`, so an empty issuer is no issuer
            jwt_issuer: sections
                .jwt_verification
                .issuer
                .clone()
                .filter(|issuer| !issuer.is_empty()),
            sso_client: sso_client(config),
            toolset_ttl_secs: Duration::try_from_secs_f64(management_ttl)
                .unwrap_or_default()
                .as_secs(),
        }
    }
}

// Reuse the typed auth settings so the client secret never needs a plaintext environment map.
fn sso_client(config: &Config) -> Option<SsoClientConfig> {
    let source = &config.sections.auth_context_sources;
    let token_endpoint = source
        .generic_token_endpoint
        .as_ref()
        .filter(|url| !url.is_empty())?;
    let client_id = source
        .generic_client_id
        .as_ref()
        .filter(|id| !id.is_empty())?;
    let secret = source
        .generic_client_secret
        .as_ref()
        .filter(|value| !value.expose_secret().is_empty())?;
    let auth_method = if config.sections.mcp_gateway_env.include_client_id {
        TokenEndpointAuthMethod::ClientSecretPost
    } else {
        TokenEndpointAuthMethod::ClientSecretBasic
    };
    Some(SsoClientConfig {
        token_endpoint: token_endpoint.clone(),
        client_id: client_id.clone(),
        client_secret: secret.clone(),
        auth_method,
    })
}
