mod tests;

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::types::Config;
use betterlite_mcp::allowed_union::UnionSettings;
use betterlite_mcp::oauth_resource::base_url::normalize_proxy_base_url;
use betterlite_server_mcp::mcp::outbound_credentials::sso_assertion_refresher::client_config::{
    SsoClientConfig, sso_client_config,
};

// httpx's _DEFAULT_TIMEOUT for the cached MCP client
const CACHED_CLIENT_TIMEOUT: Duration = Duration::from_secs(600);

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
    pub client_timeout: Duration,
}

impl McpSettings {
    #[must_use]
    pub fn new(config: &Config, environment: &BTreeMap<String, String>) -> Self {
        let sections = &config.sections;
        let gateway = &sections.mcp_gateway_env;
        let global = sections.routing_timeouts.global;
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
            sso_client: sso_client_config(environment),
            toolset_ttl_secs: UnionSettings::default().toolset_ttl_secs,
            // _default_cached_client_timeout: an explicit litellm.request_timeout replaces the default
            client_timeout: global
                .explicitly_set
                .then_some(global.seconds)
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                .unwrap_or(CACHED_CLIENT_TIMEOUT),
        }
    }
}
