use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;
use betterlite_core::api::responses_mcp_discovery::{
    AllowedServersRequest, McpToolListing, ToolListingRequest, ToolsetLookup, ToolsetLookupRequest,
};
use betterlite_core::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::decisions::Json;
use secrecy::ExposeSecret as _;
use serde::Serialize;

use super::Auth;

#[derive(Debug, Serialize)]
pub(super) struct ListingCall {
    auth: Option<String>,
    servers: Option<Vec<String>>,
    mcp_auth_header: Option<String>,
    mcp_server_auth_headers: Option<BTreeMap<String, BTreeMap<String, String>>>,
    raw_headers: Option<BTreeMap<String, String>>,
    litellm_trace_id: Option<String>,
    request_tags: Vec<Json>,
    log_list_tools_to_spendlogs: bool,
    list_tools_log_source: String,
}

pub(super) struct Catalog;

impl McpServerRegistry for Catalog {
    fn registered_servers(&self) -> Vec<MCPServer> {
        Vec::new()
    }
}

#[async_trait]
impl ToolsetCatalog for Catalog {
    type Error = Infallible;
    fn has_database(&self) -> bool {
        false
    }
    async fn toolset_by_name_cached(&self, _name: &str) -> Result<Option<MCPToolset>, Self::Error> {
        Ok(None)
    }
}

#[async_trait]
impl ToolsetPermissionSource for Catalog {
    type Error = Infallible;
    async fn resolve_toolset_permissions(
        &self,
        _toolset_ids: &[String],
    ) -> Result<BTreeMap<String, Vec<String>>, Self::Error> {
        Ok(BTreeMap::new())
    }
}

pub(super) struct Listing {
    pub tools: Vec<McpTool>,
    pub calls: Mutex<Vec<ListingCall>>,
}

#[derive(Debug, thiserror::Error)]
#[error("the listing recorder lock is poisoned")]
pub(super) struct LockError;

#[async_trait]
impl McpToolListing for Listing {
    type Auth = Auth;
    type Error = LockError;
    fn has_database(&self) -> bool {
        false
    }
    async fn list_tools(
        &self,
        request: &ToolListingRequest<'_, Auth>,
    ) -> Result<Vec<McpTool>, Self::Error> {
        let call = ListingCall {
            auth: request.auth.map(|auth| auth.user_id.clone()),
            servers: request.servers.map(<[String]>::to_vec),
            mcp_auth_header: request
                .mcp_auth_header
                .map(|secret| secret.expose_secret().to_owned()),
            mcp_server_auth_headers: request.mcp_server_auth_headers.map(|servers| {
                servers
                    .iter()
                    .map(|(name, headers)| {
                        (
                            name.clone(),
                            headers
                                .iter()
                                .map(|(key, value)| (key.clone(), value.expose_secret().to_owned()))
                                .collect(),
                        )
                    })
                    .collect()
            }),
            raw_headers: request.raw_headers.cloned(),
            litellm_trace_id: request.litellm_trace_id.map(str::to_owned),
            request_tags: request.request_tags.to_vec(),
            log_list_tools_to_spendlogs: request.log_list_tools_to_spendlogs,
            list_tools_log_source: request.list_tools_log_source.to_owned(),
        };
        self.calls.lock().map_err(|_| LockError)?.push(call);
        Ok(self.tools.clone())
    }
    async fn allowed_servers(
        &self,
        _request: &AllowedServersRequest<'_, Auth>,
    ) -> Result<Vec<MCPServer>, Self::Error> {
        Ok(Vec::new())
    }
    async fn lookup_toolset(
        &self,
        _request: &ToolsetLookupRequest<'_, Auth>,
    ) -> Result<ToolsetLookup, Self::Error> {
        Ok(ToolsetLookup::Missing)
    }
}
