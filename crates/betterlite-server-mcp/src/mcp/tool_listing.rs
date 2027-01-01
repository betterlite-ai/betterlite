pub mod alerts;
pub mod catalog;
mod classification;
mod diagnostics;
pub mod error;
pub mod fetch;
pub mod names;
mod prepare;
mod tests;

use self::catalog::{CatalogLogging, guard_catalog};
use self::diagnostics::log_failure;
use self::error::{Failure, ListingError, map_failure};
use self::fetch::ToolFetcher;
use self::names::prefix_tools;
use self::prepare::prepare;
use crate::mcp::outbound_credentials::WallClock;
use crate::mcp::upstream_auth::Headers;
use crate::mcp::upstream_client::{Caller, UpstreamClients};
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::client_auth_headers::lookup::{ServerAuthHeaders, lookup_server_auth};
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::registry_reload::ports::SharedToolOwners;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_health::instructions::ServerInstructions;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::{PrefixPolicy, get_server_prefix};
use betterlite_mcp::tool_registry::registry::ToolRegistry;
use betterlite_mcp::wire_compat::result_conversion::{GatewayTool, to_gateway_tool};
use betterlite_redact::secret::Redactor;
use futures_util::future::join_all;
use rmcp::ServiceError;
use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::sync::{Arc, LockResult, PoisonError, RwLockReadGuard};
use std::time::Duration;
use tokio::time::timeout;

pub struct ListingRequest<'call> {
    pub mcp_auth_header: Option<&'call AuthValue>,
    pub extra_headers: Headers,
    pub add_prefix: bool,
    pub caller: Caller<'call>,
    pub oauth2_headers: Option<&'call Headers>,
    pub logging: Option<&'call dyn CatalogLogging>,
}

impl Clone for ListingRequest<'_> {
    fn clone(&self) -> Self {
        Self {
            mcp_auth_header: self.mcp_auth_header,
            extra_headers: self.extra_headers.clone(),
            add_prefix: self.add_prefix,
            caller: Caller {
                auth: self.caller.auth,
                raw_headers: self.caller.raw_headers,
                client_ip: self.caller.client_ip,
                root_path: self.caller.root_path,
            },
            oauth2_headers: self.oauth2_headers,
            logging: self.logging,
        }
    }
}

impl Default for ListingRequest<'_> {
    fn default() -> Self {
        Self {
            mcp_auth_header: None,
            extra_headers: Headers::new(),
            add_prefix: true,
            caller: Caller {
                auth: None,
                raw_headers: &[],
                client_ip: None,
                root_path: "",
            },
            oauth2_headers: None,
            logging: None,
        }
    }
}

#[derive(Default)]
pub struct OwnerStore(pub SharedToolOwners);
impl OwnerStore {
    // Native reads through lock() and recovers a poisoned guard. Report the potentially incomplete mapping.
    pub fn lock(&self) -> LockResult<RwLockReadGuard<'_, ToolOwners>> {
        self.0
            .read()
            .inspect_err(|_error| tracing::warn!("MCP owner registration interrupted"))
    }
}

// The gateway shares its clients. An isolated listing can own them and change its stdio policy.
pub struct ToolListing<F, I, Clients = Arc<UpstreamClients>> {
    pub clients: Clients,
    pub fetcher: F,
    pub instructions: I,
    pub registry: SharedRegistry,
    pub local_tools: Arc<ToolRegistry>,
    pub owners: OwnerStore,
    pub prefix_policy: PrefixPolicy,
    pub timeout: Duration,
    pub clock: Arc<dyn WallClock>,
    pub redactor: Redactor,
}

impl<F, I, Clients> ToolListing<F, I, Clients>
where
    F: ToolFetcher,
    I: ServerInstructions + Sync,
    Clients: Borrow<UpstreamClients> + Sync,
{
    pub async fn list_tools(
        &self,
        allowed_servers: &[String],
        headers: &ServerAuthHeaders,
        request: &ListingRequest<'_>,
    ) -> Vec<GatewayTool> {
        let results = join_all(
            allowed_servers
                .iter()
                .map(|id| self.list_one(id, headers, request)),
        )
        .await;
        results.into_iter().flatten().collect()
    }

    async fn list_one(
        &self,
        id: &str,
        headers: &ServerAuthHeaders,
        request: &ListingRequest<'_>,
    ) -> Vec<GatewayTool> {
        let server = self.registry.read().await.server_by_id(id, None).cloned();
        let Some(record) = server else {
            tracing::warn!("MCP Server {id} not found");
            return Vec::new();
        };
        let fields = &record.fields;
        let specific = lookup_server_auth(
            headers,
            fields.alias.as_deref(),
            fields.server_name.as_deref(),
            fields.access_groups.as_deref().unwrap_or_default(),
        )
        .cloned()
        .map(AuthValue::Headers);
        let mut input = request.clone();
        input.mcp_auth_header = specific.as_ref().or(request.mcp_auth_header);
        match self
            .server_tools(&record, &input, &mut McpContext::default())
            .await
        {
            Ok(tools) => tools,
            Err(error) => {
                tracing::warn!(
                    "Failed to list tools from server {}: {error}. Continuing with other servers.",
                    fields.name
                );
                Vec::new()
            }
        }
    }

    pub async fn get_tools_for_server(&self, id: &str) -> Vec<GatewayTool> {
        let server = self.registry.read().await.server_by_id(id, None).cloned();
        let Some(record) = server else {
            tracing::warn!("MCP Server {id} not found");
            return Vec::new();
        };
        match self
            .server_tools(
                &record,
                &ListingRequest::default(),
                &mut McpContext::default(),
            )
            .await
        {
            Ok(tools) => tools,
            Err(error) => {
                tracing::warn!("Failed to get tools from server {id}: {error}");
                Vec::new()
            }
        }
    }

    pub async fn server_tools(
        &self,
        server: &MCPServer,
        request: &ListingRequest<'_>,
        context: &mut McpContext,
    ) -> Result<Vec<GatewayTool>, ListingError> {
        if self.clients.borrow().skip_blocked_stdio(server, "tool") {
            return Ok(Vec::new());
        }
        self.list_server(server, request, context)
            .await
            .map_err(|mut source| {
                // rmcp wraps failed POSTs, hiding the HTTP error from diagnostics and classification.
                if let Failure::Session(SessionError::Runtime(error)) = &mut source
                    && let SdkError::Service(ServiceError::TransportSend(send)) = error.as_ref()
                    && let Some(SdkError::Http(http)) = send.error.downcast_ref::<SdkError>()
                {
                    *error = Arc::new(SdkError::Http(Arc::clone(http)));
                }
                log_failure(&source, &server.fields.name, &self.redactor);
                map_failure(source, &server.fields.name, server.is_dcr_bridge())
            })
    }

    async fn list_server(
        &self,
        server: &MCPServer,
        request: &ListingRequest<'_>,
        context: &mut McpContext,
    ) -> Result<Vec<GatewayTool>, Failure> {
        let client = prepare(
            self.clients.borrow(),
            server,
            request,
            context,
            self.clock.now().timestamp(),
        )
        .await?;
        if server.fields.spec_path.is_some() {
            return self.openapi_tools(server, request).await;
        }
        let fetched = timeout(self.timeout, self.fetcher.fetch(client, self.timeout)).await??;
        self.instructions
            .remember_instructions(&server.fields.server_id, fetched.instructions.as_deref());
        let guarded =
            guard_catalog(server, fetched.tools, &self.prefix_policy, request.logging).await?;
        let mut owners = ToolOwners::default();
        let tools = prefix_tools(
            &guarded,
            server,
            &self.prefix_policy,
            request.add_prefix,
            &mut owners,
        )?;
        // A reload can retire the server while its upstream or guardrails are pending.
        let live = self.registry.read().await;
        if live.server_by_id(&server.fields.server_id, None) == Some(server) {
            let mut store = self
                .owners
                .0
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            store.mapping.extend(owners.mapping);
        }
        Ok(tools)
    }

    async fn openapi_tools(
        &self,
        server: &MCPServer,
        request: &ListingRequest<'_>,
    ) -> Result<Vec<GatewayTool>, Failure> {
        let prefix = format!(
            "{}{}",
            get_server_prefix(server, &self.prefix_policy).replace(' ', "_"),
            self.prefix_policy.separator
        );
        let mut tools = ToolRegistry::to_sdk_tools(&self.local_tools.list_tools(Some(&prefix)));
        let mut registered = BTreeMap::new();
        for tool in &mut tools {
            let bare = tool
                .name
                .strip_prefix(&prefix)
                .unwrap_or(&tool.name)
                .to_owned();
            registered.insert(bare.clone(), tool.name.clone());
            tool.name = bare;
        }
        let guarded = guard_catalog(server, tools, &self.prefix_policy, request.logging).await?;
        guarded
            .iter()
            .map(|tool| {
                let name = if request.add_prefix {
                    registered.get(&tool.name).unwrap_or(&tool.name)
                } else {
                    &tool.name
                };
                to_gateway_tool(tool, name).map_err(Failure::from)
            })
            .collect()
    }
}
