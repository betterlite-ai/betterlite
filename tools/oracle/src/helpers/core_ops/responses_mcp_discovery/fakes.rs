use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::responses_mcp_discovery::{
    AllowedServersRequest, McpToolListing, ToolListingRequest, ToolsetLookup, ToolsetLookupRequest,
};
use betterlite_core::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetPermissionSource,
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::{PrefixPolicy, iter_known_server_prefixes};
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::decisions::Json;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};

use super::Input;
use super::views::nested_headers;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CaseAuth {
    pub(super) user_id: String,
}

// what the listing port received; _get_tools_from_mcp_servers never gets oauth2 headers
#[derive(Debug, Clone, Serialize)]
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

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(super) struct ScriptError {
    pub(super) message: String,
}

pub(super) struct FakeRegistry {
    servers: Vec<MCPServer>,
}

impl FakeRegistry {
    pub(super) fn new(servers: &[MCPServer]) -> Self {
        Self {
            servers: servers.to_vec(),
        }
    }
}

impl McpServerRegistry for FakeRegistry {
    fn registered_servers(&self) -> Vec<MCPServer> {
        self.servers.clone()
    }
}

pub(super) struct FakeListing {
    database: bool,
    servers: Vec<MCPServer>,
    fetched: Vec<McpTool>,
    allowed: Vec<MCPServer>,
    toolset_errors: BTreeMap<String, String>,
    listing_calls: Mutex<Vec<ListingCall>>,
}

impl FakeListing {
    pub(super) fn new(input: &Input) -> Self {
        let allowed = input
            .servers
            .iter()
            .filter(|server| input.allowed_server_ids.contains(&server.fields.server_id))
            .cloned()
            .collect();
        Self {
            database: input.database,
            servers: input.servers.clone(),
            fetched: input.fetched_tools.clone(),
            allowed,
            toolset_errors: input.toolset_errors.clone(),
            listing_calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn calls(&self) -> Vec<ListingCall> {
        self.listing_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl McpToolListing for FakeListing {
    type Auth = CaseAuth;
    type Error = ScriptError;

    fn has_database(&self) -> bool {
        self.database
    }

    async fn list_tools(
        &self,
        request: &ToolListingRequest<'_, CaseAuth>,
    ) -> Result<Vec<McpTool>, ScriptError> {
        self.listing_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ListingCall {
                auth: request.auth.map(|auth| auth.user_id.clone()),
                servers: request.servers.map(<[String]>::to_vec),
                mcp_auth_header: request
                    .mcp_auth_header
                    .map(|value| value.expose_secret().to_owned()),
                mcp_server_auth_headers: nested_headers(request.mcp_server_auth_headers),
                raw_headers: request.raw_headers.cloned(),
                litellm_trace_id: request.litellm_trace_id.map(str::to_owned),
                request_tags: request.request_tags.to_vec(),
                log_list_tools_to_spendlogs: request.log_list_tools_to_spendlogs,
                list_tools_log_source: request.list_tools_log_source.to_owned(),
            });
        Ok(self.fetched.clone())
    }

    async fn allowed_servers(
        &self,
        request: &AllowedServersRequest<'_, CaseAuth>,
    ) -> Result<Vec<MCPServer>, ScriptError> {
        let Some(requested) = request.servers else {
            return Ok(self.allowed.clone());
        };
        let mut filtered: Vec<MCPServer> = Vec::new();
        for name in requested {
            if let Some(server) = self
                .allowed
                .iter()
                .find(|server| server_answers_to(server, name))
            {
                let already_kept = filtered
                    .iter()
                    .any(|kept| kept.fields.server_id == server.fields.server_id);
                if !already_kept {
                    filtered.push(server.clone());
                }
                continue;
            }

            let group_server_ids: Vec<&str> = self
                .servers
                .iter()
                .filter(|server| {
                    server
                        .fields
                        .access_groups
                        .as_ref()
                        .is_some_and(|groups| groups.iter().any(|group| group == name))
                })
                .map(|server| server.fields.server_id.as_str())
                .collect();
            for server in self
                .allowed
                .iter()
                .filter(|server| group_server_ids.contains(&server.fields.server_id.as_str()))
            {
                let already_kept = filtered
                    .iter()
                    .any(|kept| kept.fields.server_id == server.fields.server_id);
                if !already_kept {
                    filtered.push(server.clone());
                }
            }
        }
        // an explicit scope that resolves nothing allows nothing, so a name filter cannot widen it
        Ok(filtered)
    }

    async fn lookup_toolset(
        &self,
        request: &ToolsetLookupRequest<'_, CaseAuth>,
    ) -> Result<ToolsetLookup, ScriptError> {
        match self.toolset_errors.get(request.name) {
            Some(message) => Err(ScriptError {
                message: message.clone(),
            }),
            None => Ok(ToolsetLookup::Missing),
        }
    }
}

// LiteLLM's _server_answers_to: a case-insensitive hit on any prefix form the server is known by
fn server_answers_to(server: &MCPServer, name: &str) -> bool {
    let requested = name.to_lowercase();
    iter_known_server_prefixes(server, &PrefixPolicy::default())
        .iter()
        .any(|known| known.to_lowercase() == requested)
}

pub(super) struct FakePermissions;

#[async_trait]
impl ToolsetPermissionSource for FakePermissions {
    type Error = ScriptError;

    async fn resolve_toolset_permissions(
        &self,
        _toolset_ids: &[String],
    ) -> Result<BTreeMap<String, Vec<String>>, ScriptError> {
        Ok(BTreeMap::new())
    }
}
