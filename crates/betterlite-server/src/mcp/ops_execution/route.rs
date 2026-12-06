use std::collections::BTreeSet;

use betterlite_config::sections::mcp_env_values::StdioPolicy;
use betterlite_mcp::registry::servers::ServerRegistry;
use betterlite_mcp::registry::tool_owner::{ToolOwnerLookups as _, ToolOwners};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::names::{add_server_prefix_to_name, is_tool_name_prefixed};
use betterlite_mcp::server_utils::prefixes::{
    PrefixPolicy, iter_known_server_prefixes, match_known_server_prefix,
};

use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_execution::types::StandardLoggingMcpToolCall;
use crate::mcp::ops_scoping::tools::resolve_display_name;

pub trait Routing {
    fn policy(&self) -> &PrefixPolicy;
    fn registry_servers(&self) -> Vec<&MCPServer>;
    fn prefixes_of(&self, server: &MCPServer) -> Vec<String>;
    fn server_for_tool_name(&self, name: &str) -> Option<MCPServer>;
    fn server_owning_prefix(&self, name: &str) -> Option<MCPServer>;
    fn exposes_tool(&self, server: &MCPServer, tool_name: &str) -> bool;
}

// The live manager lookups: the registry, the tool owner map and the prefix policy
pub struct RegistryRouting<'registry> {
    pub registry: &'registry ServerRegistry,
    pub owners: &'registry ToolOwners,
    pub prefixes: &'registry PrefixPolicy,
    pub stdio: &'registry StdioPolicy,
}

impl Routing for RegistryRouting<'_> {
    fn policy(&self) -> &PrefixPolicy {
        self.prefixes
    }

    fn registry_servers(&self) -> Vec<&MCPServer> {
        self.registry.get_registry()
    }

    fn prefixes_of(&self, server: &MCPServer) -> Vec<String> {
        iter_known_server_prefixes(server, self.prefixes)
    }

    fn server_for_tool_name(&self, name: &str) -> Option<MCPServer> {
        self.registry
            .server_for_tool_name(name, self.owners, self.prefixes, self.stdio)
            .cloned()
    }

    fn server_owning_prefix(&self, name: &str) -> Option<MCPServer> {
        self.registry
            .server_owning_prefix(name, self.prefixes)
            .cloned()
    }

    fn exposes_tool(&self, server: &MCPServer, tool_name: &str) -> bool {
        betterlite_mcp::registry::tool_owner::server_exposes_tool(
            server,
            tool_name,
            self.owners,
            self.prefixes,
        )
    }
}

pub struct Routed {
    pub name: String,
    pub original_tool_name: String,
    pub server_name: String,
    pub requested_server: Option<MCPServer>,
    pub first_call_target: Option<MCPServer>,
    pub first_call_tool_name: String,
    pub mcp_server: Option<MCPServer>,
}

// LiteLLM's split_server_prefix_from_name: the first separator splits the pair, which is all routing reads it for
#[must_use]
pub fn split_server_prefix_from_name(prefixed_name: &str, separator: &str) -> (String, String) {
    if separator.is_empty() {
        return (prefixed_name.to_owned(), String::new());
    }
    match prefixed_name.split_once(separator) {
        Some((prefix, bare)) => (bare.to_owned(), prefix.to_owned()),
        None => (prefixed_name.to_owned(), String::new()),
    }
}

#[must_use]
pub fn strip_known_server_prefix<R: Routing>(
    routing: &R,
    name: &str,
    server: &MCPServer,
) -> String {
    let prefixes = routing.prefixes_of(server);
    match match_known_server_prefix(name, &prefixes, routing.policy()) {
        Some((_prefix, bare)) => bare,
        None => name.to_owned(),
    }
}

// LiteLLM's _execute_mcp_tool routing block, up to the server-level permission check
pub fn resolve<R: Routing>(
    routing: &R,
    name: &str,
    allowed: &[MCPServer],
    requested_server_id: Option<&str>,
) -> Result<Routed, crate::mcp::transport_checks::McpHttpError> {
    let policy = routing.policy();
    // B8195 owns the display-name reverse map; the sorted collision winner is its decision
    let name = resolve_display_name(name, allowed, policy);
    let (split_tool_name, split_server_name) =
        split_server_prefix_from_name(&name, &policy.separator);
    let requested_server = requested_server_id
        .and_then(|id| allowed.iter().find(|server| server.fields.server_id == id))
        .cloned();
    let known_prefixes = all_prefixes(routing);
    let name_is_prefixed = requested_server.is_some()
        && name.contains(&policy.separator)
        && is_tool_name_prefixed(&name, Some(&known_prefixes), &policy.separator);
    let requested_unprefixed = requested_server.is_some() && !name_is_prefixed;
    let first_call_target = if requested_unprefixed {
        requested_server.clone()
    } else {
        routing.server_owning_prefix(&name)
    };
    let first_call_tool_name = if requested_unprefixed {
        name.clone()
    } else {
        match &first_call_target {
            Some(server) => strip_known_server_prefix(routing, &name, server),
            None => name.clone(),
        }
    };
    let (mcp_server, server_name, original_tool_name) = resolve_owner(
        routing,
        &name,
        (split_tool_name, split_server_name),
        requested_server.as_ref(),
        name_is_prefixed,
    )?;
    Ok(Routed {
        name,
        original_tool_name,
        server_name,
        requested_server,
        first_call_target,
        first_call_tool_name,
        mcp_server,
    })
}

fn all_prefixes<R: Routing>(routing: &R) -> BTreeSet<String> {
    let mut prefixes = BTreeSet::new();
    for server in routing.registry_servers() {
        for prefix in routing.prefixes_of(server) {
            prefixes.insert(prefix.replace(' ', "_"));
        }
    }
    prefixes
}

type Owner = (Option<MCPServer>, String, String);

fn resolve_owner<R: Routing>(
    routing: &R,
    name: &str,
    split: (String, String),
    requested: Option<&MCPServer>,
    name_is_prefixed: bool,
) -> Result<Owner, crate::mcp::transport_checks::McpHttpError> {
    let (split_tool_name, split_server_name) = split;
    if let Some(server) = requested.filter(|_requested| !name_is_prefixed) {
        return Ok((
            Some(server.clone()),
            server.fields.name.clone(),
            name.to_owned(),
        ));
    }
    let mut mcp_server = routing.server_for_tool_name(name);
    if mcp_server.is_none()
        && let Some(server) = requested
    {
        mcp_server = prefixed_candidates(routing, server, name);
    }
    let mut server_name = split_server_name;
    let mut original_tool_name = split_tool_name;
    if let Some(server) = &mcp_server {
        server_name = server.fields.name.clone();
        original_tool_name = strip_known_server_prefix(routing, name, server);
    }
    let Some(server) = requested else {
        return Ok((mcp_server, server_name, original_tool_name));
    };
    let Some(owner) = mcp_server else {
        return Ok((
            Some(server.clone()),
            server.fields.name.clone(),
            strip_known_server_prefix(routing, name, server),
        ));
    };
    if owner.fields.server_id != server.fields.server_id {
        return Err(mismatch(owner.fields.name.as_str(), name, server));
    }
    Ok((Some(owner), server_name, original_tool_name))
}

fn prefixed_candidates<R: Routing>(
    routing: &R,
    requested: &MCPServer,
    name: &str,
) -> Option<MCPServer> {
    for prefix in routing.prefixes_of(requested) {
        let candidate = add_server_prefix_to_name(name, &prefix, &routing.policy().separator);
        if let Some(server) = routing.server_for_tool_name(&candidate) {
            return Some(server);
        }
    }
    None
}

fn mismatch(
    tool_server: &str,
    tool_name: &str,
    requested: &MCPServer,
) -> crate::mcp::transport_checks::McpHttpError {
    crate::mcp::transport_checks::McpHttpError {
        status: 403,
        detail: crate::mcp::ops_execution::types::tool_server_mismatch(
            tool_name,
            tool_server,
            &requested.fields.name,
        ),
        headers: Vec::new(),
    }
}

// LiteLLM's server-level permission gate: a non-empty server name must match a caller grant by name
#[must_use]
pub fn tool_allowed(allowed: &[MCPServer], server_name: &str) -> bool {
    !allowed.is_empty()
        && allowed
            .iter()
            .any(|server| server.fields.name == server_name)
}

// LiteLLM's _get_standard_logging_mcp_tool_call
#[must_use]
pub fn standard_logging_call<R: Routing>(
    routing: &R,
    name: &str,
    arguments: &ToolArguments,
    server_name: &str,
    session_id: Option<String>,
) -> StandardLoggingMcpToolCall {
    let lookup_name = if server_name.is_empty() {
        name.to_owned()
    } else {
        add_server_prefix_to_name(name, server_name, &routing.policy().separator)
    };
    match routing.server_for_tool_name(&lookup_name) {
        Some(server) => StandardLoggingMcpToolCall::with_server(
            name,
            server_name,
            arguments,
            session_id,
            &server,
        ),
        None => StandardLoggingMcpToolCall::without_server(name, arguments, session_id),
    }
}

// LiteLLM's warm-up gate: a server the caller may reach that does not yet expose the tool in its cache
#[must_use]
pub fn needs_warm_up<R: Routing>(
    routing: &R,
    server: Option<&MCPServer>,
    tool_name: &str,
    allowed: &[MCPServer],
) -> bool {
    let Some(server) = server else {
        return false;
    };
    !routing.exposes_tool(server, tool_name)
        && allowed
            .iter()
            .any(|entry| entry.fields.server_id == server.fields.server_id)
}
