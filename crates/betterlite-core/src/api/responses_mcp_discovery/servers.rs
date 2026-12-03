use std::fmt::Display;

use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_record::MCPServer;

use crate::api::request_model_overrides::diagnostics::DiagnosticLevel;
use crate::api::responses_mcp_selection::ports::McpServerRegistry;
use crate::api::responses_mcp_selection::records::SelectionDiagnostic;
use crate::api::responses_mcp_selection::tools::{LITELLM_PROXY_PREFIX, McpToolConfig};

use super::{McpToolListing, ToolsetLookup, ToolsetLookupRequest};

#[derive(Debug, Default)]
pub struct ResolvedServers {
    pub mcp_servers: Vec<String>,
    pub toolset_ids: Vec<String>,
    pub diagnostics: Vec<SelectionDiagnostic>,
}

// the names _get_mcp_tools_from_manager derives from the gateway tools' server_url
#[must_use]
pub fn gateway_server_names(tools: &[McpToolConfig]) -> Vec<String> {
    tools
        .iter()
        .filter_map(|tool| tool.server_url.as_deref())
        .filter(|url| url.starts_with(LITELLM_PROXY_PREFIX))
        .map(last_segment)
        .collect()
}

fn last_segment(url: &str) -> String {
    url.rsplit('/').next().unwrap_or_default().to_owned()
}

// get_mcp_server_by_name over the registry's records, with no client IP so every record is reachable
fn registry_lookup(servers: Vec<MCPServer>) -> ServerRegistry {
    ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        servers,
        Vec::new(),
    )
}

// each gateway name is a registered server, a toolset, a skipped toolset, or a plain server name
pub async fn resolve_servers<Listing, Registry, Auth>(
    listing: &Listing,
    registry: &Registry,
    auth: Option<&Auth>,
    names: &[String],
) -> ResolvedServers
where
    Listing: McpToolListing<Auth = Auth>,
    Registry: McpServerRegistry,
    Auth: Clone + Send + Sync,
{
    let lookup = registry_lookup(registry.registered_servers());
    let database = listing.has_database();
    let mut resolved = ResolvedServers::default();
    for name in names {
        if lookup.server_by_name(name, None).is_some() {
            resolved.mcp_servers.push(name.clone());
            continue;
        }
        if !database {
            resolved.mcp_servers.push(name.clone());
            continue;
        }
        let request = ToolsetLookupRequest { auth, name };
        match listing.lookup_toolset(&request).await {
            Ok(ToolsetLookup::Found { toolset_id }) => resolved.toolset_ids.push(toolset_id),
            Ok(ToolsetLookup::Denied) => resolved.diagnostics.push(denied(name)),
            Ok(ToolsetLookup::Missing) => resolved.mcp_servers.push(name.clone()),
            Err(error) => {
                resolved.diagnostics.push(unresolved(name, &error));
                resolved.mcp_servers.push(name.clone());
            }
        }
    }
    resolved
}

fn denied(name: &str) -> SelectionDiagnostic {
    SelectionDiagnostic {
        level: DiagnosticLevel::Debug.as_str(),
        message: format!("Key does not have access to toolset '{name}', skipping."),
    }
}

fn unresolved<Error>(name: &str, error: &Error) -> SelectionDiagnostic
where
    Error: Display,
{
    SelectionDiagnostic {
        level: DiagnosticLevel::Debug.as_str(),
        message: format!("Could not resolve '{name}' as toolset: {error}"),
    }
}

// toolset scope restricts through object_permission, so the name filter yields to it
#[must_use]
pub fn effective_server_filter(resolved: &ResolvedServers) -> Option<&[String]> {
    let filtered = resolved.toolset_ids.is_empty() && !resolved.mcp_servers.is_empty();
    filtered.then_some(resolved.mcp_servers.as_slice())
}

// server.server_name or server.alias or server.name, the display name the dedupe stage keys on
#[must_use]
pub fn allowed_server_names(servers: &[MCPServer]) -> Vec<String> {
    servers.iter().map(server_display_name).collect()
}

fn server_display_name(server: &MCPServer) -> String {
    let fields = &server.fields;
    fields
        .server_name
        .as_deref()
        .or(fields.alias.as_deref())
        .unwrap_or(fields.name.as_str())
        .to_owned()
}
