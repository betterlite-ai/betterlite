use super::Request;
use crate::mcp::catalog_guard::types::MCPTool;
use crate::mcp::debug::auth_diagnostics::request_context;
use crate::mcp::ops_auth::{PreparedHeaders, ServerAuth};
use crate::mcp::tool_listing::catalog::CatalogLogging;
use crate::mcp::tool_listing::error::{Failure, ListingError, map_failure};
use crate::mcp::tool_listing::fetch::ToolFetcher;
use crate::mcp::tool_listing::{ListingRequest, ToolListing};
use crate::mcp::upstream_client::{Caller, ClientRequest};
use crate::mcp::upstream_discovery::Discovery;
use crate::mcp::upstream_discovery::client::ClientFactory;
use betterlite_core::api::mcp_client_resources::types::{Prompt, Resource, ResourceTemplate};
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::registry::tool_owner::server_exposes_tool;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_health::instructions::ServerInstructions;
use betterlite_mcp::server_record::MCPServer;
use std::future::Future;
use std::sync::PoisonError;

#[derive(Clone, Copy)]
pub enum DiscoveryKind {
    Prompts,
    Resources,
    Templates,
}

#[derive(Default)]
pub struct DiscoveryItems {
    pub prompts: Vec<Prompt>,
    pub resources: Vec<Resource>,
    pub templates: Vec<ResourceTemplate>,
}

impl DiscoveryItems {
    pub fn extend(&mut self, found: Self) {
        self.prompts.extend(found.prompts);
        self.resources.extend(found.resources);
        self.templates.extend(found.templates);
    }
}

pub struct ServerCall<'call, 'request> {
    pub server: &'call MCPServer,
    pub request: &'call Request<'request>,
    pub headers: PreparedHeaders,
}

pub trait Backend: Sync {
    fn tools(
        &self,
        call: ServerCall<'_, '_>,
        context: &mut McpContext,
    ) -> impl Future<Output = Result<Vec<MCPTool>, ListingError>> + Send;
    fn discover(
        &self,
        kind: DiscoveryKind,
        call: ServerCall<'_, '_>,
    ) -> impl Future<Output = DiscoveryItems> + Send;
    fn exposes(&self, server: &MCPServer, name: &str) -> bool;
}

fn auth_value(auth: ServerAuth) -> AuthValue {
    match auth {
        ServerAuth::Headers(headers) => AuthValue::Headers(headers),
        ServerAuth::Token(token) => AuthValue::Text(token),
    }
}

pub struct Native<'state, Fetch, Instructions, Factory> {
    pub tools: &'state ToolListing<Fetch, Instructions>,
    pub discovery: &'state Discovery<Factory>,
    pub logging: Option<&'state dyn CatalogLogging>,
}

impl<Fetch: ToolFetcher, Instructions: ServerInstructions + Sync, Factory: ClientFactory> Backend
    for Native<'_, Fetch, Instructions, Factory>
{
    async fn tools(
        &self,
        call: ServerCall<'_, '_>,
        context: &mut McpContext,
    ) -> Result<Vec<MCPTool>, ListingError> {
        let auth = call.headers.auth.map(auth_value);
        let input = ListingRequest {
            mcp_auth_header: auth.as_ref(),
            extra_headers: call.headers.extra.unwrap_or_default(),
            add_prefix: true,
            caller: Caller {
                auth: call.request.headers.auth,
                raw_headers: call.request.headers.raw,
                client_ip: call.request.client_ip,
                root_path: call.request.root_path,
            },
            oauth2_headers: call.request.headers.oauth,
            logging: self.logging,
            diagnostics: call.request.headers.diagnostics,
        };
        let tools = self
            .tools
            .server_tools(call.server, &input, context)
            .await?;
        serde_json::to_string(&tools)
            .and_then(|text| serde_json::from_str(&text))
            .map_err(|source| map_failure(Failure::Json(source), &call.server.fields.name, false))
    }

    async fn discover(&self, kind: DiscoveryKind, call: ServerCall<'_, '_>) -> DiscoveryItems {
        let auth = call.headers.auth.map(auth_value);
        let input = ClientRequest {
            server: call.server,
            mcp_auth_header: auth.as_ref(),
            extra_headers: call.headers.extra.unwrap_or_default(),
            stdio_env: None,
            subject_token: None,
            protocol_override: None,
            caller: Caller {
                auth: call.request.headers.auth,
                raw_headers: call.request.headers.raw,
                client_ip: call.request.client_ip,
                root_path: call.request.root_path,
            },
        };
        let mut context = request_context(call.request.headers.diagnostics);
        let mut result = DiscoveryItems::default();
        match kind {
            DiscoveryKind::Prompts => {
                result.prompts = self.discovery.list_prompts(input, &mut context, true).await;
            }
            DiscoveryKind::Resources => {
                result.resources = self
                    .discovery
                    .list_resources(input, &mut context, true)
                    .await;
            }
            DiscoveryKind::Templates => {
                result.templates = self
                    .discovery
                    .list_templates(input, &mut context, true)
                    .await;
            }
        }
        result
    }

    fn exposes(&self, server: &MCPServer, name: &str) -> bool {
        let owners = self
            .tools
            .owners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        server_exposes_tool(server, name, &owners, &self.tools.prefix_policy)
    }
}
