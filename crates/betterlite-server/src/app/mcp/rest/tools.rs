mod access;
mod guard;
mod list;
pub mod listing;
pub mod search;
mod startup;
mod tests;
mod tokens;
use super::McpState;
use crate::app::mcp::{identity::access::LiveAccessibleSources, upstream::McpUpstream};
use crate::state::ServerState;
use std::sync::Arc;

struct Ports {
    state: Arc<ServerState>,
    mcp: Arc<McpState>,
    upstream: Arc<McpUpstream>,
    sources: Arc<LiveAccessibleSources>,
    scan: ScanSettings,
    alerts: CatalogAlerts,
    hooks: ProxyLoggingHooks,
}

use crate::api::mcp_rest_tools::{self, ScanSettings, ToolListState};
use crate::mcp_proxy_hooks::ProxyLoggingHooks;
use axum::Router;
use betterlite_server_mcp::mcp::{
    catalog_guard::prefix::PrefixPolicy, tool_listing::alerts::CatalogAlerts,
};

impl Ports {
    fn build(
        mcp: &Arc<McpState>,
        state: &Arc<ServerState>,
        upstream: &Arc<McpUpstream>,
    ) -> Option<Self> {
        let callers = mcp.identity.callers.as_ref().ok()?;
        let sections = &state.config.sections;
        let shared = &state.shared;
        Some(Self {
            state: Arc::clone(state),
            mcp: Arc::clone(mcp),
            upstream: Arc::clone(upstream),
            sources: Arc::clone(&callers.sources),
            scan: ScanSettings {
                custom_key_header_name: sections.auth_headers.custom_key_header_name.clone(),
                client_side_auth_header_name: sections.mcp_client_side_auth.header_name.clone(),
                ..ScanSettings::default()
            },
            alerts: CatalogAlerts::default(),
            hooks: ProxyLoggingHooks {
                logging: Arc::clone(&shared.proxy_logging),
                policies: Arc::clone(&shared.policies.policies),
                premium_user: shared.proxy_logging.premium_user(),
            },
        })
    }
}
pub(super) fn router(
    mcp: &Arc<McpState>,
    state: &Arc<ServerState>,
    upstream: &Arc<McpUpstream>,
) -> Router {
    let Some(ports) = Ports::build(mcp, state, upstream).map(Arc::new) else {
        return Router::new();
    };
    let registry = &state.shared.mcp_registry;
    let servers = Arc::clone(registry);
    let listing = Arc::clone(&upstream.listing);
    registry
        .parts
        .tasks
        .spawn(async move { startup::install(&servers, &listing).await });
    mcp_rest_tools::mount(ToolListState {
        ports: Arc::clone(&ports),
        hook: Arc::clone(&ports),
        registry: Arc::clone(&registry.servers),
        network: state.trusted_network.settings.as_ref().clone(),
        server_prefix: registry.prefixes.clone(),
        catalog_prefix: PrefixPolicy {
            separator: registry.prefixes.separator.clone(),
            short_prefix_enabled: registry.prefixes.short_prefix_enabled,
        },
        scan: ports.scan.clone(),
    })
}
