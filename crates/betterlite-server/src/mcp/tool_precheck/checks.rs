use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::admitted_user::DelegatedHuman;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::analytics::python::repr;
use betterlite_mcp::access::{AccessReads, RegistryReads};
use betterlite_mcp::ceilings::reads::CeilingReads;
use betterlite_mcp::server_grants::GrantReads;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::allowlist::server_applies_tool_allowlist;
use betterlite_mcp::server_utils::names::match_known_tool_name;
use betterlite_mcp::server_utils::prefixes::{PrefixPolicy, iter_known_server_prefixes};
use betterlite_mcp::tool_access::{ToolAccess, ToolReads};
use serde_json::json;

use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::tool_precheck::error::{KeyTeamAccessError, PreCheckError};
use crate::mcp::transport_checks::McpHttpError;

const DENIED_STATUS: u16 = 403;

pub fn check_tool_allowed(name: &str, server: &MCPServer) -> Result<(), PreCheckError> {
    let allowed = server.fields.allowed_tools.as_deref();
    let listed = if server_applies_tool_allowlist(server.fields.mcp_info.as_ref(), allowed) {
        let configured = allowed.unwrap_or_default();
        matches_any(name, server, configured.iter().map(String::as_str))
    } else {
        let banned = server
            .fields
            .disallowed_tools
            .as_deref()
            .unwrap_or_default();
        !matches_any(name, server, banned.iter().map(String::as_str))
    };
    if listed {
        return Ok(());
    }
    Err(denial(format!(
        "Tool {name} is not allowed for server {}. Contact proxy admin to allow this tool.",
        server.fields.name
    )))
}

pub fn check_pinned_tool(name: &str, server: &MCPServer) -> Result<(), PreCheckError> {
    let Some(pinned) = server.fields.pinned_tools.as_ref() else {
        return Ok(());
    };
    if pinned.is_empty() || matches_any(name, server, pinned.keys().map(String::as_str)) {
        return Ok(());
    }
    Err(denial(format!(
        "Tool {name} is not in the pinned tool list for server {}. Contact proxy admin to re-pin this server.",
        server.fields.name
    )))
}

pub fn check_allowed_params(
    name: &str,
    arguments: &ToolArguments,
    server: &MCPServer,
) -> Result<(), PreCheckError> {
    let Some(allowed_params) = server.fields.allowed_params.as_ref() else {
        return Ok(());
    };
    let Some(matched) = matched_allowed_params(name, server, allowed_params) else {
        return Ok(());
    };
    let Some(permitted) = allowed_params.get(matched) else {
        return Ok(());
    };
    let disallowed: Vec<&str> = arguments
        .keys()
        .map(String::as_str)
        .filter(|param| !permitted.iter().any(|allowed| allowed == param))
        .collect();
    if disallowed.is_empty() {
        return Ok(());
    }
    let denied = repr(&disallowed)?;
    let allowed = repr(permitted)?;
    Err(denial(format!(
        "Parameters {denied} are not allowed for tool {name}. Allowed parameters: {allowed}. Contact proxy admin to allow these parameters."
    )))
}

pub async fn check_key_team_tool(
    access: &dyn KeyTeamToolAccess,
    name: &str,
    server: &MCPServer,
    auth: &UserAPIKeyAuth,
) -> Result<(), PreCheckError> {
    let permitted = access
        .is_tool_allowed_for_server(name, server.fields.server_id.as_str(), auth)
        .await?;
    if permitted {
        return Ok(());
    }
    Err(denial(format!(
        "Tool '{name}' is not allowed for your key/team on server '{}'. Contact proxy admin for access.",
        server.fields.name
    )))
}

fn matched_allowed_params<'map>(
    name: &str,
    server: &MCPServer,
    allowed_params: &'map BTreeMap<String, Vec<String>>,
) -> Option<&'map str> {
    let policy = PrefixPolicy::default();
    let prefixes = iter_known_server_prefixes(server, &policy);
    match_known_tool_name(
        name,
        is_openapi(server),
        &prefixes,
        policy.separator.as_str(),
        allowed_params.keys().map(String::as_str),
    )
}

fn matches_any<'name, Names>(name: &str, server: &MCPServer, configured: Names) -> bool
where
    Names: IntoIterator<Item = &'name str>,
{
    let policy = PrefixPolicy::default();
    let prefixes = iter_known_server_prefixes(server, &policy);
    match_known_tool_name(
        name,
        is_openapi(server),
        &prefixes,
        policy.separator.as_str(),
        configured,
    )
    .is_some()
}

// an empty spec_path is no spec, the same as LiteLLM's truthiness test on the attribute
fn is_openapi(server: &MCPServer) -> bool {
    server
        .fields
        .spec_path
        .as_deref()
        .is_some_and(|path| !path.is_empty())
}

fn denial(message: String) -> PreCheckError {
    PreCheckError::Denied(McpHttpError {
        status: DENIED_STATUS,
        detail: json!({"error": message}),
        headers: Vec::new(),
    })
}

#[async_trait]
pub trait KeyTeamToolAccess: Send + Sync {
    async fn is_tool_allowed_for_server(
        &self,
        tool_name: &str,
        server_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<bool, KeyTeamAccessError>;
}

#[async_trait]
impl<R, V, G, C, H, T> KeyTeamToolAccess for ToolAccess<R, V, G, C, H, T>
where
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman + Send,
    T: ToolReads,
{
    async fn is_tool_allowed_for_server(
        &self,
        tool_name: &str,
        server_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<bool, KeyTeamAccessError> {
        ToolAccess::is_tool_allowed_for_server(self, tool_name, server_id, Some(auth))
            .await
            .map_err(KeyTeamAccessError::from)
    }
}
