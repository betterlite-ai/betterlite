use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fmt;

use async_trait::async_trait;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::decisions::Json;
use secrecy::SecretString;

use crate::api::responses_mcp_selection::records::McpPermissionContext;

pub mod context;
pub mod error;
pub mod limits;
pub mod records;
pub mod servers;
pub mod service;
pub mod transform;

mod tests;

// One method per gateway call _get_mcp_tools_from_manager makes; Auth is the caller's principal, opaque here.
#[async_trait]
pub trait McpToolListing: Send + Sync {
    type Auth: Clone + Send + Sync;
    type Error: StdError + Send + Sync + 'static;

    fn has_database(&self) -> bool;

    async fn list_tools(
        &self,
        request: &ToolListingRequest<'_, Self::Auth>,
    ) -> Result<Vec<McpTool>, Self::Error>;

    async fn allowed_servers(
        &self,
        request: &AllowedServersRequest<'_, Self::Auth>,
    ) -> Result<Vec<MCPServer>, Self::Error>;

    async fn lookup_toolset(
        &self,
        request: &ToolsetLookupRequest<'_, Self::Auth>,
    ) -> Result<ToolsetLookup, Self::Error>;
}

// _get_tools_from_mcp_servers as _get_mcp_tools_from_manager calls it: oauth2 headers are not passed.
pub struct ToolListingRequest<'request, Auth> {
    pub auth: Option<&'request Auth>,
    pub permissions: Option<&'request McpPermissionContext>,
    pub servers: Option<&'request [String]>,
    pub mcp_auth_header: Option<&'request SecretString>,
    pub mcp_server_auth_headers: Option<&'request BTreeMap<String, BTreeMap<String, SecretString>>>,
    pub raw_headers: Option<&'request BTreeMap<String, String>>,
    pub litellm_trace_id: Option<&'request str>,
    pub request_tags: &'request [Json],
    pub log_list_tools_to_spendlogs: bool,
    pub list_tools_log_source: &'request str,
}

// The raw headers are credentials, so Debug redacts them; the SecretString fields redact themselves.
impl<Auth> fmt::Debug for ToolListingRequest<'_, Auth>
where
    Auth: fmt::Debug,
{
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolListingRequest")
            .field("auth", &self.auth)
            .field("permissions", &self.permissions)
            .field("servers", &self.servers)
            .field("mcp_auth_header", &self.mcp_auth_header)
            .field("mcp_server_auth_headers", &self.mcp_server_auth_headers)
            .field(
                "raw_headers",
                &self.raw_headers.as_ref().map(|_| "[REDACTED]"),
            )
            .field("litellm_trace_id", &self.litellm_trace_id)
            .field("request_tags", &self.request_tags)
            .field(
                "log_list_tools_to_spendlogs",
                &self.log_list_tools_to_spendlogs,
            )
            .field("list_tools_log_source", &self.list_tools_log_source)
            .finish()
    }
}

// get_allowed_mcp_servers, get_mcp_servers_from_ids and the name filter as one read.
#[derive(Debug)]
pub struct AllowedServersRequest<'request, Auth> {
    pub auth: Option<&'request Auth>,
    pub permissions: Option<&'request McpPermissionContext>,
    pub servers: Option<&'request [String]>,
}

// get_toolset_by_name_cached, granted_toolset_ids and _user_has_admin_view as one lookup.
#[derive(Debug)]
pub struct ToolsetLookupRequest<'request, Auth> {
    pub auth: Option<&'request Auth>,
    pub name: &'request str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolsetLookup {
    Missing,
    Denied,
    Found { toolset_id: String },
}
