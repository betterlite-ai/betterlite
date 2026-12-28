mod tests;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::faults::list_outcomes::{ListCarrier, ListFaultCategory};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::rest_access::headers::ServerAuthHeader;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::errors::{ServerListError, UpstreamAuthError};
use betterlite_server_mcp::mcp::catalog_guard::types::MCPTool;
use betterlite_server_mcp::mcp::tool_listing::{
    ListingRequest,
    catalog::CatalogLogging,
    error::{Failure, ListingError, map_failure},
};
use betterlite_server_mcp::mcp::upstream_auth::Headers;
use betterlite_server_mcp::mcp::upstream_client::Caller;
use secrecy::SecretString;

use crate::api::mcp_rest_tools::{
    error::ToolFetchError,
    ports::{FaultTag, ListFault, ServerToolsRequest},
};
use crate::app::mcp::upstream::listing::Listing;

pub struct ServerListing<'call> {
    server: &'call MCPServer,
    auth: Option<&'call UserAPIKeyAuth>,
    client_ip: Option<&'call str>,
    raw: Vec<(String, SecretString)>,
    extra: Headers,
    server_auth: Option<AuthValue>,
    guardrails: bool,
}

impl<'call> From<ServerToolsRequest<'call>> for ServerListing<'call> {
    fn from(request: ServerToolsRequest<'call>) -> Self {
        let server_auth = request.server_auth_header.map(|header| match header {
            ServerAuthHeader::Shared(token) => AuthValue::Text(token),
            ServerAuthHeader::PerServer(headers) => AuthValue::Headers(headers),
        });
        Self {
            server: request.server,
            auth: request.user_auth,
            client_ip: request.client_ip,
            raw: request
                .raw_headers
                .iter()
                .map(|(key, value)| (key.clone(), SecretString::from(value.as_str())))
                .collect(),
            extra: request
                .extra_headers
                .into_iter()
                .flatten()
                .map(|(key, value)| (key, SecretString::from(value)))
                .collect(),
            server_auth,
            guardrails: request.guardrails,
        }
    }
}

impl ServerListing<'_> {
    fn request<'call>(&'call self, logging: &'call dyn CatalogLogging) -> ListingRequest<'call> {
        ListingRequest {
            mcp_auth_header: self.server_auth.as_ref(),
            extra_headers: self.extra.clone(),
            // The REST response identifies the server separately from the tool's name.
            add_prefix: false,
            caller: Caller {
                auth: self.auth,
                raw_headers: &self.raw,
                client_ip: self.client_ip,
                root_path: "",
            },
            oauth2_headers: None,
            logging: self.guardrails.then_some(logging),
        }
    }

    pub async fn list_server_tools(
        &self,
        listing: &Listing,
        logging: &dyn CatalogLogging,
    ) -> Result<Vec<MCPTool>, ToolFetchError> {
        let tools = listing
            .server_tools(
                self.server,
                &self.request(logging),
                &mut McpContext::default(),
            )
            .await?;
        serde_json::to_value(tools)
            .and_then(serde_json::from_value)
            .map_err(|error| {
                ToolFetchError::from(map_failure(
                    Failure::Json(error),
                    &self.server.fields.name,
                    false,
                ))
            })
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
                    tag: match fault.tag {
                        ListFaultCategory::AuthRequired => FaultTag::AuthRequired,
                        ListFaultCategory::Forbidden => FaultTag::Forbidden,
                        ListFaultCategory::Timeout => FaultTag::Timeout,
                        ListFaultCategory::Unreachable => FaultTag::Unreachable,
                        ListFaultCategory::UpstreamError => FaultTag::UpstreamError,
                        ListFaultCategory::Internal => FaultTag::Internal,
                    },
                },
            }),
        }
    }
}
