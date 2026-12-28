mod access;
mod backend;
mod call;
mod catalog;
mod direct;
mod execution;
mod guard;
mod list;
pub mod listing;
mod logs;
pub mod search;
mod startup;
mod subjects;
mod tests;
mod tokens;
mod virtual_tools;
use super::McpState;
use crate::api::mcp_rest_tool_execution::{self, ToolCallState};
use crate::api::mcp_rest_tools::{self, ScanSettings, ToolListState};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::mcp::{identity::access::LiveAccessibleSources, upstream::McpUpstream};
use crate::mcp_proxy_hooks::ProxyLoggingHooks;
use crate::state::ServerState;
use axum::Router;
use betterlite_core::api::mcp_client_resources::settings::ResourceSettings;
use betterlite_core::skills::search::SkillSearchIndex;
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_semantic::SemanticTextIndex;
use betterlite_server_mcp::mcp::catalog_guard::prefix::PrefixPolicy;
use betterlite_server_mcp::mcp::tool_call::limits::CallLimits;
use betterlite_server_mcp::mcp::tool_listing::alerts::CatalogAlerts;
use betterlite_server_mcp::{
    agent_endpoints::search::index::AgentSearchIndex,
    mcp::upstream_discovery::{Discovery, Lists, client::LiveClients},
};
use std::sync::Arc;
use tokio::runtime::Handle;
use tokio::sync::Mutex;
use tokio_util::task::LocalPoolHandle;

struct Ports {
    index: Mutex<SemanticTextIndex>,
    agent_index: AgentSearchIndex,
    skill_index: SkillSearchIndex,
    discovery: Discovery<LiveClients>,
    state: Arc<ServerState>,
    mcp: Arc<McpState>,
    upstream: Arc<McpUpstream>,
    sources: Arc<LiveAccessibleSources>,
    scan: ScanSettings,
    alerts: CatalogAlerts,
    hooks: Arc<ProxyLoggingHooks>,
    limits: CallLimits,
}
impl Ports {
    fn build(
        mcp: &Arc<McpState>,
        state: &Arc<ServerState>,
        upstream: &Arc<McpUpstream>,
    ) -> Option<Self> {
        let callers = mcp.identity.callers.as_ref().ok()?;
        let sections = &state.config.sections;
        let shared = &state.shared;
        let registry = &mcp.core.registry;
        let clients = LiveClients {
            upstream: Arc::clone(&upstream.clients),
            runtime: Arc::clone(&upstream.runtime),
            tasks: registry.parts.tasks.clone(),
            shutdown: mcp.core.health_sources.cancel.clone(),
            resources: ResourceSettings {
                listing_timeout: upstream.listing.timeout,
            },
            local: LocalPoolHandle::new(1),
        };
        let lists = Lists::new(&sections.mcp_discovery, Arc::new(TokioClock)).ok()?;
        Some(Self {
            index: Mutex::default(),
            agent_index: AgentSearchIndex::default(),
            skill_index: SkillSearchIndex::default(),
            discovery: Discovery {
                clients,
                lists,
                prefixes: registry.prefixes.clone(),
            },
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
            limits: CallLimits::default(),
            hooks: Arc::new(ProxyLoggingHooks {
                logging: Arc::clone(&shared.proxy_logging),
                policies: Arc::clone(&shared.policies.policies),
                premium_user: shared.proxy_logging.premium_user(),
            }),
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
    if let Ok(handle) = Handle::try_current() {
        let _task = registry.parts.tasks.spawn_on(
            async move { startup::install(&servers, &listing).await },
            &handle,
        );
    }
    let network = state.trusted_network.settings.as_ref().clone();
    let calls = ToolCallState {
        ports: Arc::clone(&ports),
        logs: Arc::clone(&ports),
        pre_call: pre_call_step(state),
        registry: Arc::clone(&registry.servers),
        network: network.clone(),
    };
    mcp_rest_tools::mount(ToolListState {
        ports: Arc::clone(&ports),
        hook: Arc::clone(&ports),
        registry: Arc::clone(&registry.servers),
        network,
        server_prefix: registry.prefixes.clone(),
        catalog_prefix: PrefixPolicy {
            separator: registry.prefixes.separator.clone(),
            short_prefix_enabled: registry.prefixes.short_prefix_enabled,
        },
        scan: ports.scan.clone(),
    })
    .merge(mcp_rest_tool_execution::mount(calls))
}
