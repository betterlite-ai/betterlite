pub(crate) mod chat;
mod execution;
mod hooks;
mod listing;
mod ports;
mod tests;

use super::state::McpState;
use crate::{
    guardrails::post_call_hooks::PostCallServices,
    mcp_proxy_hooks::ProxyLoggingHooks,
    state::{ServerState, shared::Shared},
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::{
    api_boundaries::ApiLimits,
    responses_mcp_discovery::{records::DiscoverySettings, service::ResponsesMcpDiscovery},
    responses_mcp_selection::records::SelectionSettings,
};
use betterlite_mcp::{allowed_union::UnionError, server_record::MCPServer};
use std::{
    marker::PhantomData,
    sync::{Arc, Weak},
};

// The SDK uses opaque JSON for discovery. Only the key captured at admission grants access.
#[derive(Clone)]
pub(crate) struct McpLlmTools<A = UserAPIKeyAuth> {
    shared: Weak<Shared>,
    hooks: Arc<ProxyLoggingHooks>,
    post: Option<Arc<PostCallServices>>,
    pub(crate) key: Option<Arc<UserAPIKeyAuth>>,
    pub(crate) settings: DiscoverySettings,
    pub(crate) key_header: Option<String>,
    identity_headers: Vec<String>,
    marker: PhantomData<A>,
}
impl<A: Clone> McpLlmTools<A> {
    pub(crate) fn from_state(state: &ServerState) -> Self {
        let sections = &state.config.sections;
        let logging = &state.shared.proxy_logging;
        let hooks = Arc::new(ProxyLoggingHooks {
            logging: Arc::clone(logging),
            policies: Arc::clone(&state.shared.policies.policies),
            premium_user: logging.premium_user(),
        });
        let headers = &sections.request_headers;
        let mut tags = SelectionSettings::default();
        tags.separator
            .clone_from(&sections.mcp_env_values.prefix_separator);
        tags.short_prefix_enabled = sections.mcp_gateway_env.short_tool_prefix;
        Self {
            shared: Arc::downgrade(&state.shared),
            post: hooks::services(state, &hooks).map(Arc::new),
            hooks,
            key: None,
            marker: PhantomData,
            settings: DiscoverySettings {
                header_name: sections.mcp_client_side_auth.header_name.clone(),
                tags,
            },
            key_header: sections.auth_headers.custom_key_header_name.clone(),
            identity_headers: headers
                .user_header_name
                .iter()
                .chain(
                    headers
                        .user_header_mappings
                        .iter()
                        .map(|mapping| &mapping.header_name),
                )
                .cloned()
                .collect(),
        }
    }

    pub(crate) fn discovery(&self) -> ResponsesMcpDiscovery<Self, Self, Self> {
        ResponsesMcpDiscovery::new(
            self.clone(),
            self.clone(),
            self.clone(),
            self.settings.clone(),
            ApiLimits::default(),
        )
    }
}
pub(crate) fn credential_names(servers: &[MCPServer]) -> Vec<String> {
    servers
        .iter()
        .flat_map(|server| server.fields.extra_headers.iter().flatten().cloned())
        .collect()
}
impl<A> McpLlmTools<A> {
    // Completion targets can be installed before the MCP area mounts. Avoid keeping Shared alive through its router.
    fn area(&self) -> Result<Arc<McpState>, UnionError> {
        self.shared
            .upgrade()
            .and_then(|state| state.mcp_area.get().cloned())
            .ok_or_else(|| UnionError::Failed("MCP is unavailable".to_owned()))
    }
}
