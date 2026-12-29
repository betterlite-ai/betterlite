pub(crate) mod chat;
mod execution;
mod hooks;
mod listing;
mod ports;
mod tests;

use super::{rest::tools::Ports, state::McpState};
use crate::{
    guardrails::post_call_hooks::PostCallServices,
    mcp_proxy_hooks::ProxyLoggingHooks,
    state::{ServerState, shared::Shared},
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_core::api::{
    responses_mcp_discovery::records::DiscoverySettings,
    responses_mcp_selection::records::SelectionSettings,
};
use betterlite_mcp::{allowed_union::UnionError, server_record::MCPServer};
use betterlite_server_mcp::mcp::ops_scoping::denial::ErrorDetail;
use std::marker::PhantomData;
use std::sync::OnceLock;
use std::sync::{Arc, Weak};

// The SDK uses opaque JSON for discovery. Only the key captured at admission grants access.
#[derive(Clone)]
pub(crate) struct McpLlmTools<A = UserAPIKeyAuth> {
    shared: Weak<Shared>,
    pub(crate) timeout: std::time::Duration,
    servers: Arc<[MCPServer]>,
    pub(crate) denied: Arc<OnceLock<ErrorDetail>>,
    pub(crate) execution: Settings,
    hooks: Arc<ProxyLoggingHooks>,
    post: Option<Arc<PostCallServices>>,
    pub(crate) key: Option<Arc<UserAPIKeyAuth>>,
    pub(crate) settings: DiscoverySettings,
    pub(crate) key_header: Option<String>,
    identity_headers: Vec<String>,
    marker: PhantomData<A>,
}
impl<A> McpLlmTools<A> {
    pub(crate) fn from_state(state: &ServerState) -> Self {
        let sections = &state.config.sections;
        let logging = &state.shared.proxy_logging;
        let hooks = Arc::new(ProxyLoggingHooks {
            logging: Arc::clone(logging),
            policies: Arc::clone(&state.shared.policies.policies),
            premium_user: logging.premium_user(),
        });
        let headers = &sections.request_headers;
        let names = headers.user_header_name.iter();
        let mapped = headers.user_header_mappings.iter().map(|m| &m.header_name);
        let tags = SelectionSettings {
            separator: sections.mcp_env_values.prefix_separator.clone(),
            short_prefix_enabled: sections.mcp_gateway_env.short_tool_prefix,
            disable_user_agent_tags: false,
            extra_spend_tag_headers: Vec::new(),
        };
        Self {
            timeout: std::time::Duration::from_secs(300),
            shared: Arc::downgrade(&state.shared),
            servers: Arc::default(),
            denied: Arc::default(),
            execution: sections.responses_mcp_execute,
            post: hooks::services(state, &hooks).map(Arc::new),
            hooks,
            key: None,
            marker: PhantomData,
            settings: DiscoverySettings {
                header_name: sections.mcp_client_side_auth.header_name.clone(),
                tags,
            },
            key_header: sections.auth_headers.custom_key_header_name.clone(),
            identity_headers: names.chain(mapped).cloned().collect(),
        }
    }
    // Completion targets can be installed before the MCP area mounts. Avoid keeping Shared alive through its router.
    fn area(&self) -> Result<Arc<McpState>, UnionError> {
        self.shared
            .upgrade()
            .and_then(|state| state.mcp_area.get().cloned())
            .ok_or_else(|| UnionError::Failed("MCP is unavailable".to_owned()))
    }
    fn services(&self) -> Result<Ports, UnionError> {
        let area = self.area()?;
        let upstream = area.upstream.as_ref().map_err(ports::failed)?;
        area.server
            .upgrade()
            .and_then(|state| Ports::build(&area, &state, upstream))
            .ok_or_else(|| UnionError::Failed("MCP services unavailable".to_owned()))
    }
    pub(crate) async fn snapshot(&mut self, area: &McpState) {
        let live = area.core.registry.servers.read().await;
        self.servers = live.get_registry().into_iter().cloned().collect();
    }
    pub(crate) fn credential_names(&self) -> Vec<String> {
        self.servers
            .iter()
            .flat_map(|server| server.fields.extra_headers.iter().flatten().cloned())
            .chain([self.settings.header_name.clone()])
            .collect()
    }
}
