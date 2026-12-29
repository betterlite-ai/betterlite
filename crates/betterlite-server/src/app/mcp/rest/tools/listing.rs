mod tests;
use super::{
    Ports,
    execution::byok,
    tokens::{Database, rows},
};
use crate::api::mcp_rest_tools::error::ToolFetchError;
use crate::api::mcp_rest_tools::ports::{FaultTag, ListFault, ServerToolsRequest};
use crate::app::mcp::upstream::listing::Listing;
use betterlite_auth::admitted_key::key_identity;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::faults::list_outcomes::{ListCarrier, ListFaultCategory as Category};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::rest_access::headers::ServerAuthHeader;
use betterlite_mcp::wire_compat::errors::{ServerListError, UpstreamAuthError};
use betterlite_server_mcp::mcp::catalog_guard::types::MCPTool;
use betterlite_server_mcp::mcp::ops_auth::byok::ByokError;
use betterlite_server_mcp::mcp::tool_call::{credentials::byok_header, error::CallError};
use betterlite_server_mcp::mcp::tool_listing::error::{Failure, ListingError, map_failure};
use betterlite_server_mcp::mcp::tool_listing::{
    ListingRequest as Request, catalog::CatalogLogging as Log,
};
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
    pub(super) async fn resolve_byok(&mut self, ports: &Ports) -> Result<(), ToolFetchError> {
        let server = self.input.server;
        if !server.fields.is_byok {
            return Ok(());
        }
        let fail = |error| listing_error(&server.fields.name, error);
        let store = rows(ports).map_err(|_error| fail(None))?;
        let cipher = &ports.mcp.core.registry.parts.cipher;
        let db = store.as_ref().map(|rows| Database { rows, cipher });
        let root = self
            .input
            .root
            .unwrap_or(&ports.upstream.clients.settings.scalar_root_path);
        let checks = byok(ports, db.as_ref(), root);
        let user = self
            .input
            .user_auth
            .and_then(|key| key_identity(key).user_id);
        if self.auth.is_some() {
            checks
                .check(server, user.as_deref())
                .await
                .map_err(|error| fail(Some(CallError::Byok(error))))?;
        } else {
            let token = byok_header(&checks, server, user.as_deref(), None)
                .await
                .map_err(|error| fail(Some(error)))?;
            self.auth = token.map(AuthValue::Text);
        }
        Ok(())
    }

    fn request<'call>(&'call self, log: &'call dyn Log, path: &'call str) -> Request<'call> {
        let input = &self.input;
        let extra = input.extra_headers.iter().flatten();
        Request {
            mcp_auth_header: self.auth.as_ref(),
            extra_headers: extra
                .map(|(key, value)| (key.clone(), SecretString::from(value.as_str())))
                .collect(),
            add_prefix: false,
            caller: Caller {
                auth: input.user_auth,
                raw_headers: &self.raw,
                client_ip: input.client_ip,
                root_path: input.root.unwrap_or(path),
            },
            logging: input.guardrails.then_some(log),
            oauth2_headers: None,
        }
    }

    pub(super) async fn list_server_tools(
        &self,
        listing: &Listing,
        logging: &dyn Log,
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

fn listing_error(server: &str, error: Option<CallError>) -> ToolFetchError {
    let server_name = server.to_owned();
    if let Some(CallError::Byok(ByokError::Challenge {
        status,
        www_authenticate,
        ..
    })) = error
    {
        ToolFetchError::UpstreamAuth(UpstreamAuthError {
            status_code: status,
            www_authenticate,
            server_name,
        })
    } else {
        ToolFetchError::Listed(ServerListError {
            server_name,
            fault: ListFault {
                tag: FaultTag::Internal,
                status_code: None,
            },
        })
    }
}
