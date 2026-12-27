use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_mcp::client::sdk_runtime::runtime::SdkRuntime;
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::server_health::instructions::ServerInstructions;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_redact::secret::Redactor;
use betterlite_server_mcp::mcp::outbound_credentials::SystemWallClock;
use betterlite_server_mcp::mcp::tool_listing::{ToolListing, fetch::NativeFetcher};
use betterlite_server_mcp::mcp::upstream_client::UpstreamClients;
use tokio::runtime::Handle;
use tokio::time::timeout;
use tokio_util::sync::DropGuard;

use crate::app::mcp::core::{McpCore, health::McpHealth};
use crate::state::shared::Shared;

// The generic ops backend only requires Sync. Put the Arc around the gateway's concrete Send service.
pub struct Instructions(pub Arc<McpHealth>);

impl ServerInstructions for Instructions {
    fn remember_instructions(&self, server_id: &str, instructions: Option<&str>) {
        self.0.remember_instructions(server_id, instructions);
    }

    async fn ensure_instructions_cached(&self, server: &MCPServer) {
        self.0.ensure_instructions_cached(server).await;
    }

    fn instructions_are_ready(&self, server: &MCPServer) -> bool {
        self.0.instructions_are_ready(server)
    }

    fn last_probe_within_cooldown(&self, server_id: &str) -> bool {
        self.0.last_probe_within_cooldown(server_id)
    }

    fn record_instructions_probe(&self, server_id: &str) {
        self.0.record_instructions_probe(server_id);
    }
}

pub type Listing = ToolListing<NativeFetcher, Instructions>;

pub(super) fn build(
    core: &McpCore,
    clients: &Arc<UpstreamClients>,
    fetcher: NativeFetcher,
    deadline: Duration,
    redactor: &Redactor,
) -> Arc<Listing> {
    let prefix_policy = PrefixPolicy {
        separator: core.settings.prefix_separator.clone(),
        short_prefix_enabled: core.settings.short_tool_prefix,
    };
    Arc::new(ToolListing {
        clients: Arc::clone(clients),
        fetcher,
        instructions: Instructions(Arc::clone(&core.health)),
        registry: Arc::clone(&core.registry.servers),
        local_tools: Arc::clone(&core.registry.tools),
        owners: Mutex::new(ToolOwners::default()),
        prefix_policy,
        timeout: deadline,
        clock: Arc::new(SystemWallClock),
        redactor: redactor.clone(),
    })
}

pub(super) fn fetcher(
    core: &McpCore,
    shared: &Shared,
    runtime: &Arc<SdkRuntime>,
) -> (NativeFetcher, DropGuard) {
    let cancelled = core.health_sources.cancel.clone();
    let guard = cancelled.clone().drop_guard();
    let tracker = shared.http.tracker.clone();
    let shutdown = Arc::clone(&shared.shutdown);
    let tasks = tracker.clone();
    let token = cancelled.clone();
    // ShutdownState exposes only a flag. The watcher must also exit if the tracker drains first.
    let watch = async move {
        while !shutdown.is_shutting_down() && !tasks.is_closed() {
            if timeout(Duration::from_millis(100), token.cancelled())
                .await
                .is_ok()
            {
                return;
            }
        }
        token.cancel();
    };
    if let Ok(handle) = Handle::try_current() {
        let _watcher = tracker.spawn_on(watch, &handle);
    }
    let fetcher = NativeFetcher {
        runtime: Arc::clone(runtime),
        tracker,
        cancelled,
    };
    (fetcher, guard)
}
