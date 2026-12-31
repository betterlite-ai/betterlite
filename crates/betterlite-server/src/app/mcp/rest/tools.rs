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
use crate::api::mcp_rest_tools::facts::CallerFacts;
use crate::api::mcp_rest_tools::{self, ScanSettings, ToolListState};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::mcp::{
    identity::access::{LiveAccessibleSources, Snapshot},
    llm_tools::listing::ListingError,
    transport::scope::LiveScope,
    upstream::McpUpstream,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::mcp_proxy_hooks::ProxyLoggingHooks;
use crate::state::ServerState;
use axum::body::to_bytes;
use axum::http::{StatusCode, header};
use axum::middleware::map_response;
use axum::response::{IntoResponse as _, Response};
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::mcp_client_resources::settings::ResourceSettings;
use betterlite_core::skills::search::SkillSearchIndex;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_semantic::SemanticTextIndex;
use betterlite_server_mcp::mcp::catalog_guard::guard::GuardrailHook;
use betterlite_server_mcp::mcp::catalog_guard::prefix::PrefixPolicy;
use betterlite_server_mcp::mcp::ops_listing::{backend::Backend, credentials::Credentials};
use betterlite_server_mcp::mcp::tool_call::limits::CallLimits;
use betterlite_server_mcp::mcp::tool_listing::{alerts::CatalogAlerts, catalog::CatalogLogging};
use betterlite_server_mcp::mcp::{
    catalog_guard::{guard::CallerContext, types::MCPTool},
    ops_execution::{
        guardrails::PostCallGuardrails as _,
        managed::{ManagedCall, ManagedError, ManagedTools as _},
        types::RequestData,
    },
    ops_listing::{Operations, Request, error::OperationsError, logging::ListingLog},
    tool_precheck::records::RequestLogger,
};
use betterlite_server_mcp::{
    agent_endpoints::search::index::AgentSearchIndex,
    mcp::upstream_discovery::{Discovery, Lists, client::LiveClients},
};
use secrecy::ExposeSecret as _;
use std::sync::{Arc, PoisonError};
use tokio::runtime::Handle;
use tokio::sync::Mutex;
use tokio_util::task::LocalPoolHandle;
use uuid::Uuid;

pub(in crate::app::mcp) struct Ports {
    index: Mutex<SemanticTextIndex>,
    agent_index: AgentSearchIndex,
    skill_index: SkillSearchIndex,
    pub(in crate::app::mcp) discovery: Arc<Discovery<LiveClients>>,
    pub(in crate::app::mcp) state: Arc<ServerState>,
    pub(in crate::app::mcp) mcp: Arc<McpState>,
    pub(in crate::app::mcp) upstream: Arc<McpUpstream>,
    pub(in crate::app::mcp) sources: Arc<LiveAccessibleSources>,
    scan: ScanSettings,
    alerts: Arc<CatalogAlerts>,
    pub(in crate::app::mcp) hooks: Arc<ProxyLoggingHooks>,
    pub(in crate::app::mcp) call_id: fn() -> Uuid,
    limits: Arc<CallLimits>,
}
impl Ports {
    pub(in crate::app::mcp) fn group_rows(&self) -> Option<McpTableStore<'_>> {
        tokens::rows(self)
            .inspect_err(|error| tracing::warn!(%error, "MCP group database unavailable"))
            .ok()
            .flatten()
    }

    pub(in crate::app::mcp) async fn model_call(
        &self,
        request: ManagedCall<'_>,
        logger: Option<Arc<dyn RequestLogger>>,
    ) -> Result<ToolCallResult, ManagedError> {
        let hooks = Arc::new(guard::CallHooks {
            proxy: Arc::clone(&self.hooks),
            logger,
        });
        let managed = execution::Managed {
            ports: self,
            hooks: &hooks,
            sink: None,
        };
        managed.call(request).await
    }
    pub(in crate::app::mcp) async fn model_tools<L>(
        &self,
        request: &Request<'_>,
        log: L,
    ) -> Result<Vec<MCPTool>, ListingError>
    where
        L: ListingLog,
    {
        let key = request.headers.auth;
        let hook = guard::Guard(Arc::clone(&self.hooks), key);
        let raw = request.headers.raw;
        let headers = raw
            .iter()
            .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
            .collect();
        let scan = self.scan().await;
        let facts = key.map(CallerFacts::read).transpose()?;
        let caller = facts.map(|identity| CallerContext {
            user_id: identity.user_id,
            team_id: identity.team_id,
            end_user_id: identity.end_user_id,
            api_key_hash: identity.api_key_hash,
        });
        let mut logging = guard::catalog_log(self, &hook, &headers, &scan);
        logging.caller = caller.as_ref();
        let store = tokens::rows(self).map_err(OperationsError::Service)?;
        let cipher = &self.mcp.core.registry.parts.cipher;
        let db = store.as_ref().map(|rows| tokens::Database { rows, cipher });
        let operations = scoped_catalog(self, db.as_ref(), Some(&logging), request.root_path, log);
        Ok(Box::pin(operations.get_tools(request)).await?.tools)
    }
    pub(in crate::app::mcp) async fn model_post_call(
        &self,
        response: CallToolResult,
        data: &RequestData,
        key: Option<&UserAPIKeyAuth>,
        logger: &dyn RequestLogger,
    ) -> Result<CallToolResult, ProxyHookError> {
        guard::Post(self, Some(logger))
            .post_mcp_call(response, data, key)
            .await
    }
    async fn access_snapshot(&self) -> Result<Snapshot<'_>, RestAccessError> {
        self.sources
            .snapshot()
            .await
            .map_err(|error| RestAccessError::Port(error.to_string()))
    }
    pub(in crate::app::mcp) async fn scan(&self) -> ScanSettings {
        let mut scan = self.scan.clone();
        let live = self.mcp.core.registry.servers.read().await;
        let servers = live.get_registry();
        scan.upstream_credential_names = servers
            .into_iter()
            .flat_map(|server| server.fields.extra_headers.iter().flatten().cloned())
            .collect();
        scan
    }
    fn shared_discovery(
        mcp: &McpState,
        state: &ServerState,
        upstream: &McpUpstream,
    ) -> Option<Arc<Discovery<LiveClients>>> {
        // The REST mount and model calls must share one local worker and discovery cache.
        let mut slot = mcp.discovery.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(active) = slot.as_ref() {
            return Some(Arc::clone(active));
        }
        let lists = Lists::new(&state.config.sections.mcp_discovery, Arc::new(TokioClock)).ok()?;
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
        Some(Arc::clone(slot.insert(Arc::new(Discovery {
            clients,
            lists,
            prefixes: registry.prefixes.clone(),
        }))))
    }
    pub(in crate::app::mcp) fn build(
        mcp: &Arc<McpState>,
        state: &Arc<ServerState>,
        upstream: &Arc<McpUpstream>,
    ) -> Option<Self> {
        let callers = mcp.identity.callers.as_ref().ok()?;
        Some(Self {
            index: Mutex::default(),
            agent_index: AgentSearchIndex::default(),
            skill_index: SkillSearchIndex::default(),
            discovery: Self::shared_discovery(mcp, state, upstream)?,
            call_id: mcp.id,
            state: Arc::clone(state),
            mcp: Arc::clone(mcp),
            upstream: Arc::clone(upstream),
            sources: Arc::clone(&callers.sources),
            scan: scan_settings(state),
            alerts: Arc::clone(&mcp.alerts),
            limits: Arc::clone(&mcp.limits),
            hooks: Arc::new(ProxyLoggingHooks {
                logging: Arc::clone(&state.shared.proxy_logging),
                policies: Arc::clone(&state.shared.policies.policies),
                premium_user: state.shared.proxy_logging.premium_user(),
            }),
        })
    }
}
fn scoped_catalog<'request, L>(
    ports: &'request Ports,
    db: Option<&'request tokens::Database<'request>>,
    logging: Option<&'request dyn CatalogLogging>,
    root: &'request str,
    log: L,
) -> Operations<impl Backend + 'request, impl Credentials + 'request, LiveScope<'request>, L> {
    let catalog = catalog::catalog(ports, db, logging, root);
    Operations {
        source: catalog.source,
        credentials: catalog.credentials,
        access: LiveScope(ports),
        log,
        prefixes: catalog.prefixes,
        timeout: catalog.timeout,
    }
}
pub(in crate::app::mcp) fn scan_settings(state: &ServerState) -> ScanSettings {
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
    let calls = ToolCallState {
        ports: Arc::clone(&ports),
        logs: Arc::clone(&ports),
        pre_call: Arc::new(RestPreCall {
            ports: Arc::clone(&ports),
            step: pre_call_step(state),
        }),
        registry: Arc::clone(&registry.servers),
        network: state.trusted_network.settings.as_ref().clone(),
    };
    mcp_rest_tools::mount(list_state(ports, None))
        .merge(mcp_rest_tool_execution::mount(calls).route_layer(map_response(tool_reply)))
}

pub(in crate::app::mcp) fn list_state(
    ports: Arc<Ports>,
    caller: Option<&UserAPIKeyAuth>,
) -> ToolListState<Ports, impl GuardrailHook + Send + Sync + '_> {
    let registry = &ports.state.shared.mcp_registry;
    ToolListState {
        hook: Arc::new(guard::Guard(Arc::clone(&ports.hooks), caller)),
        registry: Arc::clone(&registry.servers),
        network: ports.state.trusted_network.settings.as_ref().clone(),
        server_prefix: registry.prefixes.clone(),
        catalog_prefix: PrefixPolicy {
            separator: registry.prefixes.separator.clone(),
            short_prefix_enabled: registry.prefixes.short_prefix_enabled,
        },
        scan: ports.scan.clone(),
        ports,
    }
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
