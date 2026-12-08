use std::collections::BTreeMap;
use std::error::Error as StdError;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::analytics::python::repr;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::allowlist::server_applies_tool_allowlist;
use betterlite_mcp::server_utils::names::match_known_tool_name;
use betterlite_mcp::server_utils::prefixes::{PrefixPolicy, iter_known_server_prefixes};
use serde::Serialize;

use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::tool_precheck::error::{CheckError, PreCheckError};
use crate::mcp::transport_checks::McpHttpError;

const DENIED_STATUS: u16 = 403;

// the server's configured tool lists: the allowlist or banned list, then the pinned catalog
pub fn check_tool_allowed(
    name: &str,
    server: &MCPServer,
    policy: &PrefixPolicy,
) -> Result<(), CheckError> {
    let allowed = server.fields.allowed_tools.as_deref();
    let listed = if server_applies_tool_allowlist(server.fields.mcp_info.as_ref(), allowed) {
        let configured = allowed.unwrap_or_default();
        matches_any(name, server, policy, configured.iter().map(String::as_str))
    } else {
        let banned = server
            .fields
            .disallowed_tools
            .as_deref()
            .unwrap_or_default();
        !matches_any(name, server, policy, banned.iter().map(String::as_str))
    };
    if !listed {
        return Err(denial(&format!(
            "Tool {name} is not allowed for server {}. Contact proxy admin to allow this tool.",
            server.fields.name
        )));
    }
    let Some(pinned) = server.fields.pinned_tools.as_ref() else {
        return Ok(());
    };
    if !pinned.is_empty() && !matches_any(name, server, policy, pinned.keys().map(String::as_str)) {
        return Err(denial(&format!(
            "Tool {name} is not in the pinned tool list for server {}. Contact proxy admin to re-pin this server.",
            server.fields.name
        )));
    }
    Ok(())
}

pub fn check_allowed_params(
    name: &str,
    arguments: &ToolArguments,
    server: &MCPServer,
    policy: &PrefixPolicy,
) -> Result<(), CheckError> {
    let Some(allowed_params) = server.fields.allowed_params.as_ref() else {
        return Ok(());
    };
    let Some(matched) = matched_allowed_params(name, server, policy, allowed_params) else {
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
    Err(denial(&format!(
        "Parameters {denied} are not allowed for tool {name}. Allowed parameters: {allowed}. Contact proxy admin to allow these parameters."
    )))
}

pub async fn check_key_team_tool<Access>(
    access: &dyn KeyTeamToolAccess<Error = Access>,
    name: &str,
    server: &MCPServer,
    auth: &UserAPIKeyAuth,
) -> Result<(), PreCheckError<Access>>
where
    Access: StdError + Send + Sync + 'static,
{
    let permitted = match access
        .is_tool_allowed_for_server(name, server.fields.server_id.as_str(), auth)
        .await
    {
        Ok(permitted) => permitted,
        Err(error) => return Err(PreCheckError::Access(error)),
    };
    if permitted {
        return Ok(());
    }
    Err(PreCheckError::Check(denial(&format!(
        "Tool '{name}' is not allowed for your key/team on server '{}'. Contact proxy admin for access.",
        server.fields.name
    ))))
}

fn matched_allowed_params<'map>(
    name: &str,
    server: &MCPServer,
    policy: &PrefixPolicy,
    allowed_params: &'map BTreeMap<String, Vec<String>>,
) -> Option<&'map str> {
    let prefixes = iter_known_server_prefixes(server, policy);
    match_known_tool_name(
        name,
        is_openapi(server),
        &prefixes,
        policy.separator.as_str(),
        allowed_params.keys().map(String::as_str),
    )
}

fn matches_any<'name, Names>(
    name: &str,
    server: &MCPServer,
    policy: &PrefixPolicy,
    configured: Names,
) -> bool
where
    Names: IntoIterator<Item = &'name str>,
{
    let prefixes = iter_known_server_prefixes(server, policy);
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

#[derive(Serialize)]
struct DenialBody {
    error: String,
}

fn denial(message: &str) -> CheckError {
    let body = DenialBody {
        error: message.to_owned(),
    };
    CheckError::Denied(McpHttpError {
        status: DENIED_STATUS,
        detail: serde_json::to_value(body).unwrap_or(JsonValue::Null),
        headers: Vec::new(),
    })
}

#[async_trait]
pub trait KeyTeamToolAccess: Send + Sync {
    type Error: StdError + Send + Sync + 'static;
    async fn is_tool_allowed_for_server(
        &self,
        tool_name: &str,
        server_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<bool, Self::Error>;
}
