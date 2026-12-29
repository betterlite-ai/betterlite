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
mod pre_call;
mod reply;
pub mod search;
mod startup;
mod subjects;
mod tests;
mod tokens;
mod virtual_tools;
use self::pre_call::RestPreCall;
use super::McpState;
use crate::api::mcp_rest_tool_execution::{self, ToolCallState};
use crate::api::mcp_rest_tools::{self, ScanSettings, ToolListState};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::mcp::{
    identity::access::{LiveAccessibleSources, Snapshot},
    upstream::McpUpstream,
};
use crate::mcp_proxy_hooks::ProxyLoggingHooks;
use crate::state::ServerState;
use axum::body::to_bytes;
use axum::http::{StatusCode, header};
use axum::middleware::map_response;
use axum::response::{IntoResponse as _, Response};
use axum::{Json, Router};
use betterlite_auth::key_context::view::token_view;
use betterlite_core::api::mcp_client_resources::settings::ResourceSettings;
use betterlite_core::skills::search::SkillSearchIndex;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_mcp::access_group_servers::servers_from_access_groups;
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::server_record::MCPServer;
use betterlite_semantic::SemanticTextIndex;
use betterlite_server_mcp::mcp::catalog_guard::prefix::PrefixPolicy;
use betterlite_server_mcp::mcp::ops_auth::initialize::{InitializeAccess, check_access};
use betterlite_server_mcp::mcp::ops_gateway::backend::ScopedCall;
use betterlite_server_mcp::mcp::ops_scoping::denial::Denial;
use betterlite_server_mcp::mcp::tool_call::limits::CallLimits;
use betterlite_server_mcp::mcp::tool_listing::alerts::CatalogAlerts;
use betterlite_server_mcp::{
    agent_endpoints::search::index::AgentSearchIndex,
    mcp::upstream_discovery::{Discovery, Lists, client::LiveClients},
};
use std::sync::{Arc, PoisonError};
use tokio::runtime::Handle;
use tokio::sync::Mutex;
use tokio_util::task::LocalPoolHandle;
use uuid::Uuid;

pub(in crate::app::mcp) struct Ports {
    index: Mutex<SemanticTextIndex>,
    agent_index: AgentSearchIndex,
    skill_index: SkillSearchIndex,
    discovery: Discovery<LiveClients>,
    pub(in crate::app::mcp) state: Arc<ServerState>,
    pub(in crate::app::mcp) mcp: Arc<McpState>,
    pub(in crate::app::mcp) upstream: Arc<McpUpstream>,
    pub(in crate::app::mcp) sources: Arc<LiveAccessibleSources>,
    scan: ScanSettings,
    alerts: CatalogAlerts,
    hooks: Arc<ProxyLoggingHooks>,
    call_id: fn() -> Uuid,
    limits: CallLimits,
}
impl Ports {
    pub(in crate::app::mcp) async fn group_members(&self, groups: &[String]) -> Vec<String> {
        let store = tokens::rows(self)
            .inspect_err(|error| tracing::warn!(%error, "MCP group database unavailable"))
            .ok()
            .flatten();
        servers_from_access_groups(
            &self.mcp.core.registry.servers,
            store.as_ref(),
            groups,
            false,
        )
        .await
        .inspect_err(|error| tracing::warn!(%error, "MCP group read failed"))
        .unwrap_or_default()
    }

    pub(in crate::app::mcp) async fn check_initialize(
        &self,
        allowed: &[MCPServer],
        call: ScopedCall<'_>,
    ) -> Result<(), Denial> {
        let access = InitializeAccess {
            allowed,
            has_api_key: call
                .auth
                .is_some_and(|auth| token_view(auth).api_key_present),
            requested: call.names,
        };
        Box::pin(check_access(&access, catalog::denial(self, call))).await
    }
    async fn access_snapshot(&self) -> Result<Snapshot<'_>, RestAccessError> {
        self.sources
            .snapshot()
            .await
            .map_err(|error| RestAccessError::Port(error.to_string()))
    }
    async fn scan(&self) -> ScanSettings {
        let mut scan = self.scan.clone();
        let live = self.mcp.core.registry.servers.read().await;
        let servers = live.get_registry();
        scan.upstream_credential_names = servers
            .into_iter()
            .flat_map(|server| server.fields.extra_headers.iter().flatten().cloned())
            .collect();
        scan
    }
    pub(in crate::app::mcp) fn share(self) -> Arc<Self> {
        let slot = Arc::clone(&self.mcp.backend);
        let mut current = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ports) = current.as_ref().and_then(|lookup| lookup()) {
            return ports;
        }
        let ports = Arc::new(self);
        let weak = Arc::downgrade(&ports);
        *current = Some(Arc::new(move || weak.upgrade()));
        ports
    }
    pub(in crate::app::mcp) fn build(
        mcp: &Arc<McpState>,
        state: &Arc<ServerState>,
        upstream: &Arc<McpUpstream>,
    ) -> Option<Self> {
        Self::with_call_id(
            Arc::clone(mcp),
            Arc::clone(state),
            Arc::clone(upstream),
            Uuid::new_v4,
        )
    }

    fn discovery(
        mcp: &McpState,
        state: &ServerState,
        upstream: &McpUpstream,
    ) -> Option<Discovery<LiveClients>> {
        let registry = &mcp.core.registry;
        let settings = &state.config.sections.mcp_discovery;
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
        Some(Discovery {
            clients,
            lists: Lists::new(settings, Arc::new(TokioClock)).ok()?,
            prefixes: registry.prefixes.clone(),
        })
    }

    pub(in crate::app::mcp) fn with_call_id(
        mcp: Arc<McpState>,
        state: Arc<ServerState>,
        upstream: Arc<McpUpstream>,
        call_id: fn() -> Uuid,
    ) -> Option<Self> {
        let callers = mcp.identity.callers.as_ref().ok()?;
        Some(Self {
            index: Mutex::default(),
            agent_index: AgentSearchIndex::default(),
            skill_index: SkillSearchIndex::default(),
            discovery: Self::discovery(&mcp, &state, &upstream)?,
            sources: Arc::clone(&callers.sources),
            call_id,
            scan: scan_settings(&state),
            alerts: CatalogAlerts::default(),
            limits: CallLimits::default(),
            hooks: Arc::new(ProxyLoggingHooks {
                logging: Arc::clone(&state.shared.proxy_logging),
                policies: Arc::clone(&state.shared.policies.policies),
                premium_user: state.shared.proxy_logging.premium_user(),
            }),
            state,
            mcp,
            upstream,
        })
    }
}
fn scan_settings(state: &ServerState) -> ScanSettings {
    let sections = &state.config.sections;
    let headers = &sections.request_headers;
    let mapped = headers
        .user_header_mappings
        .iter()
        .map(|mapping| &mapping.header_name);
    ScanSettings {
        custom_key_header_name: sections.auth_headers.custom_key_header_name.clone(),
        client_side_auth_header_name: sections.mcp_client_side_auth.header_name.clone(),
        identity_header_names: headers
            .user_header_name
            .iter()
            .chain(mapped)
            .cloned()
            .collect(),
        upstream_credential_names: Vec::new(),
    }
}
pub(super) fn router(services: Ports) -> Router {
    let ports = services.share();
    let state = &ports.state;
    let registry = &state.shared.mcp_registry;
    if Handle::try_current().is_ok() {
        startup::install(registry, &ports.upstream.listing);
    }
    let network = state.trusted_network.settings.as_ref().clone();
    let calls = ToolCallState {
        ports: Arc::clone(&ports),
        logs: Arc::clone(&ports),
        pre_call: Arc::new(RestPreCall {
            ports: Arc::clone(&ports),
            step: pre_call_step(state),
        }),
        registry: Arc::clone(&registry.servers),
        network: network.clone(),
    };
    mcp_rest_tools::mount(ToolListState {
        ports: Arc::clone(&ports),
        hook: Arc::new(guard::Guard(Arc::clone(&ports.hooks), None)),
        registry: Arc::clone(&registry.servers),
        network,
        server_prefix: registry.prefixes.clone(),
        catalog_prefix: PrefixPolicy {
            separator: registry.prefixes.separator.clone(),
            short_prefix_enabled: registry.prefixes.short_prefix_enabled,
        },
        scan: ports.scan.clone(),
    })
    .merge(mcp_rest_tool_execution::mount(calls).route_layer(map_response(tool_reply)))
}

async fn tool_reply(response: Response) -> Response {
    if response.status() != StatusCode::OK {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, TransportLimits::DEFAULT.body_bytes).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(result) = Json::<reply::ToolReply>::from_bytes(&bytes) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let rendered = result.into_response();
    if rendered.status() != StatusCode::OK {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    (parts, rendered).into_response()
}
