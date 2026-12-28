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
use crate::app::mcp::{identity::access::LiveAccessibleSources, upstream::McpUpstream};
use crate::mcp_proxy_hooks::ProxyLoggingHooks;
use crate::state::ServerState;
use axum::body::{Body, HttpBody as _, to_bytes};
use axum::http::{StatusCode, header};
use axum::middleware::map_response;
use axum::response::{IntoResponse as _, Response};
use axum::{Json, Router};
use betterlite_config::sections::settings::JsonValue;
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

pub(super) struct Ports {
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
    async fn scan(&self) -> ScanSettings {
        let mut scan = self.scan.clone();
        let live = self.mcp.core.registry.servers.read().await;
        scan.upstream_credential_names = live
            .get_registry()
            .into_iter()
            .flat_map(|server| server.fields.extra_headers.iter().flatten().cloned())
            .collect();
        scan
    }
    pub(super) fn build(
        mcp: &Arc<McpState>,
        state: &Arc<ServerState>,
        upstream: &Arc<McpUpstream>,
    ) -> Option<Self> {
        let callers = mcp.identity.callers.as_ref().ok()?;
        let sections = &state.config.sections;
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
        let headers = &sections.request_headers;
        Some(Self {
            index: Mutex::default(),
            agent_index: AgentSearchIndex::default(),
            skill_index: SkillSearchIndex::default(),
            discovery: Discovery {
                clients,
                lists: Lists::new(&sections.mcp_discovery, Arc::new(TokioClock)).ok()?,
                prefixes: registry.prefixes.clone(),
            },
            state: Arc::clone(state),
            mcp: Arc::clone(mcp),
            upstream: Arc::clone(upstream),
            sources: Arc::clone(&callers.sources),
            scan: ScanSettings {
                custom_key_header_name: sections.auth_headers.custom_key_header_name.clone(),
                client_side_auth_header_name: sections.mcp_client_side_auth.header_name.clone(),
                identity_header_names: headers
                    .user_header_name
                    .iter()
                    .chain(headers.user_header_mappings.iter().map(|m| &m.header_name))
                    .cloned()
                    .collect(),
                upstream_credential_names: Vec::new(),
            },
            alerts: CatalogAlerts::default(),
            limits: CallLimits::default(),
            hooks: Arc::new(ProxyLoggingHooks {
                logging: Arc::clone(&state.shared.proxy_logging),
                policies: Arc::clone(&state.shared.policies.policies),
                premium_user: state.shared.proxy_logging.premium_user(),
            }),
        })
    }
}
pub(super) fn router(services: Ports) -> Router {
    let ports = Arc::new(services);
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
    let exact_size = response
        .body()
        .size_hint()
        .exact()
        .and_then(|length| usize::try_from(length).ok());
    let (StatusCode::OK, Some(size)) = (response.status(), exact_size) else {
        return response;
    };
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, size).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(Json(JsonValue::Object(mut object))) = Json::from_bytes(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    object.entry("_meta").or_insert(JsonValue::Null);
    object.entry("structuredContent").or_insert(JsonValue::Null);
    object
        .entry("resultType")
        .or_insert_with(|| JsonValue::from("complete"));
    if let Some(JsonValue::Array(content)) = object.get_mut("content") {
        for block in content.iter_mut().filter_map(JsonValue::as_object_mut) {
            block.entry("_meta").or_insert(JsonValue::Null);
            block.entry("annotations").or_insert(JsonValue::Null);
        }
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    (parts, Json(object)).into_response()
}
