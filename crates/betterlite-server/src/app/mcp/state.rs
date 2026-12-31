mod tests;

use betterlite_core::api::mcp_client_resources::settings::ResourceSettings;
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_sdk::mcp_loop::{GatewayRuntime, error::McpLoopSetupError};
use betterlite_server_mcp::mcp::{
    tool_call::limits::CallLimits,
    tool_listing::alerts::CatalogAlerts,
    upstream_discovery::{Discovery, Lists, client::LiveClients},
};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use chrono::{DateTime, Utc};
use std::borrow::Borrow;
use std::ops::Deref;
use std::sync::{Arc, Mutex, PoisonError};
use tokio_util::task::LocalPoolHandle;
use uuid::Uuid;

use betterlite_mcp::config_loader::ports::InstructionsCache;
use betterlite_server_mcp::mcp::startup_diagnostics::check_separator;

use super::transport::{BackendSlot, build_transport, instructions, ports::ProdPorts};
use crate::app::mcp::core::McpCore;
use crate::app::mcp::core::health::McpHealth;
use crate::app::mcp::identity::McpIdentity;
use crate::app::mcp::oauth_flows::McpOauth;
use crate::app::mcp::tokens::McpTokens;
use crate::app::mcp::upstream::{McpUpstream, UpstreamBuildError};
use crate::state::ServerState;
use betterlite_server_mcp::mcp::transport_handler::McpTransport;

// LiteLLM's MCP module globals: one value per process that the keyed routes, the public routes and start all read
pub struct McpServices {
    pub transport: Arc<McpTransport<ProdPorts>>,
    pub backend: Arc<BackendSlot>,
    pub now: fn() -> DateTime<Utc>,
    pub id: fn() -> Uuid,
    pub chat: Result<GatewayRuntime, McpLoopSetupError>,
    pub limits: Arc<CallLimits>,
    pub alerts: Arc<CatalogAlerts>,
    pub discovery: Mutex<Option<Arc<Discovery<LiveClients>>>>,
    pub core: McpCore,
    pub identity: McpIdentity,
    pub tokens: McpTokens,
    pub oauth: McpOauth,
    pub upstream: Result<Arc<McpUpstream>, Arc<UpstreamBuildError>>,
}

// Check Send and Sync at construction so every ServerState user needn't traverse MCP's weak links back to it.
pub struct McpState(Box<dyn Borrow<McpServices> + Send + Sync>);

// ast-grep-ignore: no-deref-impls - this owning pointer borrows the same boxed services for all mounts
impl Deref for McpState {
    type Target = McpServices;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().borrow()
    }
}

impl McpState {
    // a second build would split the per-user caches between the keyed and the public routes
    #[must_use]
    pub fn shared(state: &Arc<ServerState>) -> Arc<Self> {
        let held = state
            .shared
            .mcp_area
            .get_or_init(|| Arc::new(Self::build(state)));
        Arc::clone(held)
    }

    pub(super) fn shared_discovery(
        &self,
        state: &ServerState,
        upstream: &McpUpstream,
    ) -> Option<Arc<Discovery<LiveClients>>> {
        // The REST mount and model calls must share one local worker and discovery cache.
        let mut slot = self
            .discovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(active) = slot.as_ref() {
            return Some(Arc::clone(active));
        }
        let lists = Lists::new(&state.config.sections.mcp_discovery, Arc::new(TokioClock)).ok()?;
        let registry = &self.core.registry;
        let clients = LiveClients {
            upstream: Arc::clone(&upstream.clients),
            runtime: Arc::clone(&upstream.runtime),
            tasks: registry.parts.tasks.clone(),
            shutdown: self.core.health_sources.cancel.clone(),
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

    fn chat_runtime() -> Result<GatewayRuntime, McpLoopSetupError> {
        CollectedCounter::bundled()
            .map(|counter| GatewayRuntime {
                counter,
                clock: || Utc::now().timestamp(),
                id: Uuid::new_v4,
            })
            .ok_or(McpLoopSetupError::Counter)
            .inspect_err(|error| tracing::error!(%error))
    }

    fn build(state: &Arc<ServerState>) -> Self {
        let core = McpCore::build(&state.config, &state.shared);
        let instructions: Arc<dyn InstructionsCache> = Arc::<McpHealth>::clone(&core.health);
        if let Err(error) = core.registry.instructions.cache.set(instructions) {
            tracing::error!(%error, "MCP registry already has an instructions cache");
        }
        // LiteLLM probes the separator at import time, so an invalid one warns once per process
        check_separator(&core.settings.prefix_separator);
        let identity = McpIdentity::build(&core, &state.config, &state.shared);
        identity.gateway.bind(state);
        let tokens = McpTokens::build(&core, &identity, &state.shared);
        let oauth = McpOauth::build(&core, &identity, &tokens, &state.config, &state.shared);
        if oauth.route_auth.state.set(Arc::downgrade(state)).is_err() {
            tracing::error!("MCP OAuth authentication already bound");
        }
        let upstream = McpUpstream::build(&core, &tokens, state)
            .map(Arc::new)
            .map_err(Arc::new);
        instructions::bind(&core, upstream.as_ref().ok());
        let (transport, backend) = build_transport(state);
        Self(Box::new(McpServices {
            transport,
            backend,
            now: Utc::now,
            id: Uuid::new_v4,
            chat: Self::chat_runtime(),
            limits: Arc::default(),
            alerts: Arc::default(),
            discovery: Mutex::default(),
            core,
            identity,
            tokens,
            oauth,
            upstream,
        }))
    }
}
