macro_rules! wire_fields {
    ($target:ty, $value_type:ty; $($name:literal : $value:expr),+ $(,)?) => {{
        use std::result::Result as WireResult;
        [$(($name.to_owned(), serde_json::to_value(&$value).and_then(serde_json::from_value::<$value_type>))),+]
            .into_iter()
            .map(|(name, value)| value.map(|item| (name, item)))
            .collect::<WireResult<$target, serde_json::Error>>()
    }};
}

pub(crate) mod chat;
mod execution;
mod hooks;
pub(crate) mod listing;
pub(crate) mod logging;
mod ports;
mod tests;

use super::rest::tools::{Ports, scan_settings};
use super::state::McpState;
use crate::api::mcp_rest_tools::ScanSettings;
use crate::state::ServerState;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_core::api::responses_mcp_discovery::records::DiscoverySettings;
use betterlite_core::api::responses_mcp_selection::records::SelectionSettings;
use betterlite_logging::logging_state::LoggingState;
use betterlite_mcp::{allowed_union::UnionError, server_record::MCPServer};
use betterlite_server_mcp::mcp::tool_precheck::records::GuardrailLogWriter;
use chrono::{DateTime, Utc};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, Weak};
use uuid::Uuid;

// The SDK uses opaque JSON for discovery. Only the key captured at admission grants access.
#[derive(Clone)]
pub(crate) struct McpLlmTools<A = UserAPIKeyAuth> {
    pub(crate) lookup_area: AreaLookup,
    servers: Arc<[MCPServer]>,
    pub(crate) execution: Settings,
    writer: Arc<GuardrailLogWriter>,
    pending: Arc<Mutex<Option<LoggingState>>>,
    rejection: Arc<hooks::Rejection>,
    now: fn() -> DateTime<Utc>,
    id: fn() -> Uuid,
    pub(crate) key: Option<Arc<UserAPIKeyAuth>>,
    pub(crate) settings: DiscoverySettings,
    pub(crate) scan: ScanSettings,
    marker: PhantomData<fn() -> A>,
}
impl<A> McpLlmTools<A> {
    pub(crate) fn from_state(state: &ServerState) -> Self {
        let sections = &state.config.sections;
        let tags = SelectionSettings {
            separator: sections.mcp_env_values.prefix_separator.clone(),
            short_prefix_enabled: sections.mcp_gateway_env.short_tool_prefix,
            disable_user_agent_tags: false,
            extra_spend_tag_headers: Vec::new(),
        };
        // Completion targets can be installed before the MCP area mounts. Avoid keeping Shared alive through its router.
        let weak = Arc::downgrade(&state.shared);
        Self {
            lookup_area: Arc::new(move || {
                let area = weak.upgrade().and_then(|live| live.mcp_area.get().cloned());
                area.ok_or_else(|| UnionError::Failed("MCP is unavailable".to_owned()))
            }),
            servers: Arc::default(),
            execution: sections.responses_mcp_execute,
            writer: Arc::new(GuardrailLogWriter {
                target: Mutex::default(),
            }),
            key: None,
            pending: Arc::default(),
            rejection: Arc::default(),
            now: Utc::now,
            id: Uuid::new_v4,
            marker: PhantomData,
            settings: DiscoverySettings {
                header_name: sections.mcp_client_side_auth.header_name.clone(),
                tags,
            },
            scan: scan_settings(state),
        }
    }
    fn services(&self) -> Result<Ports, UnionError> {
        let area = (self.lookup_area)()?;
        let upstream = area.upstream.as_ref().map_err(ports::failed)?;
        let server = area.oauth.route_auth.state.get().and_then(Weak::upgrade);
        server
            .and_then(|state| Ports::build(&area, &state, upstream))
            .ok_or_else(|| UnionError::Failed("MCP services unavailable".to_owned()))
    }
    pub(crate) async fn snapshot(&mut self, area: &McpState) {
        self.pending = Arc::default();
        self.rejection = Arc::default();
        self.id = area.id;
        self.now = area.now;
        self.writer = Arc::new(GuardrailLogWriter {
            target: Mutex::default(),
        });
        let live = area.core.registry.servers.read().await;
        self.servers = live.get_registry().into_iter().cloned().collect();
        self.scan.upstream_credential_names = self
            .servers
            .iter()
            .flat_map(|server| server.fields.extra_headers.iter().flatten().cloned())
            .chain([self.settings.header_name.clone()])
            .collect();
    }
}
pub(crate) type AreaLookup = Arc<dyn Fn() -> Result<Arc<McpState>, UnionError> + Send + Sync>;
