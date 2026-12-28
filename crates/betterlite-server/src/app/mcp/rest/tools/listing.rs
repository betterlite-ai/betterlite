mod tests;
use crate::api::mcp_rest_tools::error::ToolFetchError;
use crate::api::mcp_rest_tools::ports::{FaultTag, ListFault, ServerToolsRequest};
use crate::app::mcp::upstream::listing::Listing;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::faults::list_outcomes::{ListCarrier, ListFaultCategory as Category};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::rest_access::headers::ServerAuthHeader;
use betterlite_mcp::wire_compat::errors::{ServerListError, UpstreamAuthError};
use betterlite_server_mcp::mcp::catalog_guard::types::MCPTool;
use betterlite_server_mcp::mcp::tool_listing::ListingRequest;
use betterlite_server_mcp::mcp::tool_listing::catalog::CatalogLogging;
use betterlite_server_mcp::mcp::tool_listing::error::{Failure, ListingError, map_failure};
use betterlite_server_mcp::mcp::upstream_client::Caller;
use secrecy::SecretString;

pub(super) struct ServerListing<'call> {
    input: ServerToolsRequest<'call>,
    raw: Vec<(String, SecretString)>,
    auth: Option<AuthValue>,
}

impl<'call> From<ServerToolsRequest<'call>> for ServerListing<'call> {
    fn from(mut input: ServerToolsRequest<'call>) -> Self {
        let auth = input.server_auth_header.take().map(|header| match header {
            ServerAuthHeader::Shared(token) => AuthValue::Text(token),
            ServerAuthHeader::PerServer(headers) => AuthValue::Headers(headers),
        });
        let raw = input
            .raw_headers
            .iter()
            .map(|(key, value)| (key.clone(), SecretString::from(value.as_str())))
            .collect();
        Self { input, raw, auth }
    }
}
impl ServerListing<'_> {
    fn request<'a>(&'a self, log: &'a dyn CatalogLogging, root: &'a str) -> ListingRequest<'a> {
        let input = &self.input;
        let extra = input.extra_headers.iter().flatten();
        ListingRequest {
            mcp_auth_header: self.auth.as_ref(),
            extra_headers: extra
                .map(|(key, value)| (key.clone(), SecretString::from(value.as_str())))
                .collect(),
            add_prefix: false,
            caller: Caller {
                auth: input.user_auth,
                raw_headers: &self.raw,
                client_ip: input.client_ip,
                root_path: root,
            },
            logging: input.guardrails.then_some(log),
            oauth2_headers: None,
        }
    }

    pub(super) async fn list_server_tools(
        &self,
        listing: &Listing,
        logging: &dyn CatalogLogging,
    ) -> Result<Vec<MCPTool>, ToolFetchError> {
        let server = self.input.server;
        let request = self.request(logging, &listing.clients.settings.scalar_root_path);
        let mut context = McpContext::default();
        let tools = listing.server_tools(server, &request, &mut context).await?;
        let name = &server.fields.name;
        let decoded = serde_json::to_value(tools).and_then(serde_json::from_value);
        Ok(decoded.map_err(|error| map_failure(Failure::Json(error), name, false))?)
    }
}
impl From<ListingError> for ToolFetchError {
    fn from(error: ListingError) -> Self {
        let ListingError::Failed { carrier, .. } = error;
        match carrier {
            ListCarrier::UpstreamAuth {
                status_code,
                www_authenticate,
                server_name,
            } => Self::UpstreamAuth(UpstreamAuthError {
                status_code,
                www_authenticate,
                server_name,
            }),
            ListCarrier::ServerList { fault, server_name } => Self::Listed(ServerListError {
                server_name,
                fault: ListFault {
                    status_code: fault.status_code,
                    tag: FaultTag::from(fault.tag),
                },
            }),
        }
    }
}
impl From<Category> for FaultTag {
    fn from(tag: Category) -> Self {
        match tag {
            Category::AuthRequired => Self::AuthRequired,
            Category::Forbidden => Self::Forbidden,
            Category::Timeout => Self::Timeout,
            Category::Unreachable => Self::Unreachable,
            Category::UpstreamError => Self::UpstreamError,
            Category::Internal => Self::Internal,
        }
    }
}
