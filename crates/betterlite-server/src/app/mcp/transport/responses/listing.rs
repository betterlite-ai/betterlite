use super::{Caller, McpLlmTools, McpTool, Ports};
use crate::app::mcp::llm_tools::listing::ListingError;
use crate::app::mcp::transport::scope::LiveScope;
use async_trait::async_trait;
use betterlite_core::api::{
    responses_create::error::ListingFailure,
    responses_mcp_discovery::{
        AllowedServersRequest, McpToolListing, ToolListingRequest, ToolsetLookup,
        ToolsetLookupRequest,
    },
    responses_mcp_dispatch::interception::{DispatchPolicy as _, input::tag_texts},
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::{
    catalog_guard::headers::HeaderSanitizeContext,
    ops_auth::HeaderInput,
    ops_listing::{Request, error::OperationsError, logging::SpendLog, scope::Scope as _},
};
use secrecy::SecretString;

pub(super) struct AppListing<'call> {
    pub(super) ports: &'call Ports,
    pub(super) names: [String; 1],
    pub(super) caller: &'call Caller,
    pub(super) gateway: &'call McpLlmTools<Json>,
}

impl AppListing<'_> {
    fn request<'call>(
        &'call self,
        listing: Option<&ToolListingRequest<'call, Json>>,
    ) -> Request<'call> {
        let per_server = listing.and_then(|input| input.mcp_server_auth_headers);
        let fallback = listing.and_then(|input| input.mcp_auth_header);
        Request {
            headers: HeaderInput {
                auth: Some(&self.caller.auth),
                raw: &[],
                per_server,
                fallback,
                oauth: None,
                scope: None,
            },
            // Keep the registered name intact even if its decoded path segment contains a slash.
            names: Some(&self.names),
            client_ip: self.caller.address.as_deref(),
            root_path: &self.ports.upstream.clients.settings.scalar_root_path,
            proxy_mode: false,
        }
    }
}

#[async_trait]
impl McpToolListing for AppListing<'_> {
    type Auth = Json;
    type Error = ListingFailure;

    fn has_database(&self) -> bool {
        self.gateway.has_database()
    }

    async fn lookup_toolset(
        &self,
        request: &ToolsetLookupRequest<'_, Json>,
    ) -> Result<ToolsetLookup, ListingFailure> {
        self.gateway
            .lookup_toolset(request)
            .await
            .map_err(McpLlmTools::listing)
    }

    async fn list_tools(
        &self,
        input: &ToolListingRequest<'_, Json>,
    ) -> Result<Vec<McpTool>, ListingFailure> {
        let raw: Vec<_> = input
            .raw_headers
            .into_iter()
            .flatten()
            .map(|(key, value)| (key.clone(), SecretString::from(value.as_str())))
            .collect();
        let mut request = self.request(Some(input));
        request.headers.raw = &raw;
        let tags = tag_texts(input.request_tags);
        let spend = SpendLog {
            sink: self.ports,
            source: Some(input.list_tools_log_source),
            trace_id: input.litellm_trace_id,
            tags: Some(&tags),
            header_policy: HeaderSanitizeContext::from(&self.gateway.scan),
        };
        let tools = Box::pin(self.ports.model_tools(&request, spend))
            .await
            .map_err(McpLlmTools::listing)?;
        let encoded = serde_json::to_value(tools).map_err(ListingFailure::Json)?;
        serde_json::from_value(encoded).map_err(ListingFailure::Json)
    }

    async fn allowed_servers(
        &self,
        _input: &AllowedServersRequest<'_, Json>,
    ) -> Result<Vec<MCPServer>, ListingFailure> {
        LiveScope(self.ports)
            .servers(&self.request(None))
            .await
            .map_err(|error| {
                McpLlmTools::listing(ListingError::Operations(OperationsError::Scope(error)))
            })
    }
}
