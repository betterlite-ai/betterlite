use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_metadata_safety::identity::get_chain_id_from_headers;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use crate::mcp::debug::auth_diagnostics::SharedAuthDiagnostics;
use crate::mcp::upstream_auth::Headers;

// LiteLLM's prepare_context arguments, still in their session-storage shapes
pub struct PrepareInput {
    pub user_api_key_auth: Option<UserAPIKeyAuth>,
    pub mcp_auth_header: Option<SecretString>,
    pub mcp_servers: Option<Vec<String>>,
    pub mcp_server_auth_headers: Option<ServerAuthHeaders>,
    pub oauth2_headers: Option<Headers>,
    pub raw_headers: Option<BTreeMap<String, SecretString>>,
    pub client_ip: Option<String>,
    pub mcp_proxy_mode: bool,
    pub wire_compat: WireCompat,
    pub protocol_version: Option<String>,
}

// LiteLLM's OperationContext: the one request context every gateway operation reads
pub struct OperationContext {
    pub user_api_key_auth: Option<UserAPIKeyAuth>,
    pub mcp_auth_header: Option<SecretString>,
    pub mcp_servers: Option<Vec<String>>,
    pub mcp_server_auth_headers: Option<ServerAuthHeaders>,
    pub oauth2_headers: Option<Headers>,
    pub raw_headers: Vec<(String, SecretString)>,
    pub client_ip: Option<String>,
    pub mcp_proxy_mode: bool,
    pub wire_compat: WireCompat,
    pub protocol_version: Option<String>,
    pub diagnostics: Option<SharedAuthDiagnostics>,
}

#[must_use]
pub fn prepare_context(input: PrepareInput) -> OperationContext {
    OperationContext {
        user_api_key_auth: input.user_api_key_auth,
        mcp_auth_header: input.mcp_auth_header,
        mcp_servers: input.mcp_servers,
        mcp_server_auth_headers: input.mcp_server_auth_headers,
        oauth2_headers: input.oauth2_headers,
        raw_headers: input
            .raw_headers
            .map_or_else(Vec::new, |values| values.into_iter().collect()),
        client_ip: input.client_ip,
        mcp_proxy_mode: input.mcp_proxy_mode,
        wire_compat: input.wire_compat,
        protocol_version: input.protocol_version,
        diagnostics: None,
    }
}

impl Default for OperationContext {
    fn default() -> Self {
        Self {
            user_api_key_auth: None,
            mcp_auth_header: None,
            mcp_servers: None,
            mcp_server_auth_headers: None,
            oauth2_headers: None,
            raw_headers: Vec::new(),
            client_ip: None,
            mcp_proxy_mode: false,
            wire_compat: WireCompat::Legacy,
            protocol_version: None,
            diagnostics: None,
        }
    }
}

impl OperationContext {
    // LiteLLM sets the trace and session id from the request headers when call_mcp_tool builds its logging body
    #[must_use]
    pub fn chain_id(&self) -> Option<String> {
        let plain: IndexMap<String, String> = self
            .raw_headers
            .iter()
            .filter(|(_name, value)| !value.expose_secret().is_empty())
            .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
            .collect();
        get_chain_id_from_headers(&plain)
    }
}
