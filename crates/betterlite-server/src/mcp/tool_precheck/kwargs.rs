use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_mcp::server_record::MCPServer;
use secrecy::SecretString;

use crate::mcp::catalog_guard::headers::{HeaderSanitizeContext, logging_safe_mcp_headers};
use crate::mcp::hook_payloads::{GuardrailContext, McpHookKwargs, ToolArguments};
use crate::mcp::tool_precheck::error::CheckError;

const AUTHORIZATION: &str = "authorization";
const BEARER_PREFIX: &str = "bearer ";

pub struct PreCallHookInputs<'call> {
    pub name: &'call str,
    pub arguments: &'call ToolArguments,
    pub server_name: &'call str,
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub server: &'call MCPServer,
    pub raw_headers: &'call BTreeMap<String, String>,
    pub header_context: &'call HeaderSanitizeContext<'call>,
    pub guardrail_context: Option<&'call GuardrailContext>,
}

pub struct DuringHookInputs<'call> {
    pub name: &'call str,
    pub arguments: &'call ToolArguments,
    pub server_name: &'call str,
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub guardrail_context: Option<&'call GuardrailContext>,
}

pub fn pre_call_kwargs(inputs: &PreCallHookInputs<'_>) -> Result<McpHookKwargs, CheckError> {
    let mut kwargs = McpHookKwargs {
        guardrail_context: inputs.guardrail_context.cloned().unwrap_or_default(),
        name: inputs.name.to_owned(),
        arguments: inputs.arguments.clone(),
        server_name: None,
        mcp_rate_limit_server_name: None,
        user_api_key_auth: None,
        user_api_key_user_id: None,
        user_api_key_team_id: None,
        user_api_key_end_user_id: None,
        user_api_key_hash: None,
        user_api_key_request_route: None,
        incoming_bearer_token: None,
        headers: BTreeMap::new(),
        model: None,
        mcp_tool_description: None,
        mcp_input_schema: None,
        extra_headers: None,
    };
    kwargs.server_name = Some(inputs.server_name.to_owned());
    kwargs.mcp_rate_limit_server_name = Some(rate_limit_name(inputs.server));
    if let Some(auth) = inputs.auth {
        apply_auth(&mut kwargs, auth)?;
    }
    kwargs.incoming_bearer_token = bearer_token(inputs.raw_headers);
    kwargs.headers = logging_safe_mcp_headers(inputs.raw_headers, inputs.header_context);
    Ok(kwargs)
}

pub fn during_kwargs(inputs: &DuringHookInputs<'_>) -> Result<McpHookKwargs, CheckError> {
    let mut kwargs = McpHookKwargs {
        guardrail_context: inputs.guardrail_context.cloned().unwrap_or_default(),
        name: inputs.name.to_owned(),
        arguments: inputs.arguments.clone(),
        server_name: None,
        mcp_rate_limit_server_name: None,
        user_api_key_auth: None,
        user_api_key_user_id: None,
        user_api_key_team_id: None,
        user_api_key_end_user_id: None,
        user_api_key_hash: None,
        user_api_key_request_route: None,
        incoming_bearer_token: None,
        headers: BTreeMap::new(),
        model: None,
        mcp_tool_description: None,
        mcp_input_schema: None,
        extra_headers: None,
    };
    kwargs.server_name = Some(inputs.server_name.to_owned());
    if let Some(auth) = inputs.auth {
        // Python's during hook kwargs carry the auth record and not its id fields
        let value = serde_json::to_value(auth).map_err(CheckError::Data)?;
        kwargs.user_api_key_auth = Some(serde_json::from_value(value).map_err(CheckError::Data)?);
    }
    Ok(kwargs)
}

fn apply_auth(kwargs: &mut McpHookKwargs, auth: &UserAPIKeyAuth) -> Result<(), CheckError> {
    let value = serde_json::to_value(auth).map_err(CheckError::Data)?;
    let facts: PrincipalFacts = serde_json::from_value(value.clone()).map_err(CheckError::Data)?;
    kwargs.user_api_key_auth = Some(serde_json::from_value(value).map_err(CheckError::Data)?);
    kwargs.user_api_key_user_id = facts.user_id;
    kwargs.user_api_key_team_id = facts.team_id;
    kwargs.user_api_key_end_user_id = facts.end_user_id;
    // Python's getattr(auth, "api_key_hash", None) is always None; auth.api_key holds the safe hash
    kwargs.user_api_key_hash = facts.api_key_hash;
    Ok(())
}

fn rate_limit_name(server: &MCPServer) -> String {
    let first = [
        server.fields.alias.as_deref(),
        server.fields.server_name.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find(|value| !value.is_empty());
    first.unwrap_or(server.fields.name.as_str()).to_owned()
}

fn bearer_token(headers: &BTreeMap<String, String>) -> Option<SecretString> {
    let value = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(AUTHORIZATION))
        .map(|(_, value)| value.as_str())?;
    let prefix = value.get(..BEARER_PREFIX.len())?;
    if !prefix.eq_ignore_ascii_case(BEARER_PREFIX) {
        return None;
    }
    value.get(BEARER_PREFIX.len()..).map(SecretString::from)
}
