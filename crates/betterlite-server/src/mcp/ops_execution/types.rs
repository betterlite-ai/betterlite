use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::oauth_resource::resource_identity::redact_mcp_resource_url;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;

use crate::mcp::debug::auth_diagnostics::SharedAuthDiagnostics;
use crate::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use crate::mcp::ops_scoping::ancillary::session_id;
use crate::mcp::upstream_auth::{Headers, RawHeaders};
use betterlite_models::decisions::Json;

// LiteLLM's kwargs: the REST path and the MCP transport each pass what the guardrails and logging callbacks read
pub type RequestData = IndexMap<String, Json>;

// LiteLLM's _MCP_CREDENTIAL_REQUEST_FIELDS: a field holding a live credential never reaches a failure hook
pub const CREDENTIAL_REQUEST_FIELDS: [&str; 5] = [
    "raw_headers",
    "mcp_auth_header",
    "mcp_server_auth_headers",
    "oauth2_headers",
    "user_api_key_auth",
];

pub struct Call<'call> {
    pub name: &'call str,
    pub arguments: &'call ToolArguments,
    pub allowed_servers: &'call [MCPServer],
    pub requested_server_id: Option<&'call str>,
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub mcp_auth_header: Option<SecretString>,
    pub server_auth_headers: Option<&'call ServerAuthHeaders>,
    pub oauth2_headers: Option<&'call Headers>,
    pub raw_headers: &'call RawHeaders,
    pub client_ip: Option<&'call str>,
    pub root_path: &'call str,
    pub scalar_root_path: &'call str,
    pub guardrail_context: Option<&'call GuardrailContext>,
    pub request_data: &'call RequestData,
    pub wire_compat: WireCompat,
    pub start_time: DateTime<FixedOffset>,
    pub diagnostics: Option<&'call SharedAuthDiagnostics>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StandardLoggingMcpToolCall {
    pub name: String,
    pub arguments: ToolArguments,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_server_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_server_logo_url: Option<String>,
    pub namespaced_tool_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_auth_mode: Option<MCPAuth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_server_resource: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_server_cost_info: Option<JsonValue>,
}

impl StandardLoggingMcpToolCall {
    #[must_use]
    pub fn without_server(
        name: &str,
        arguments: &ToolArguments,
        session_id: Option<String>,
    ) -> Self {
        Self {
            name: name.to_owned(),
            arguments: arguments.clone(),
            mcp_server_name: None,
            mcp_server_logo_url: None,
            namespaced_tool_name: name.to_owned(),
            mcp_session_id: session_id,
            mcp_auth_mode: None,
            mcp_server_resource: None,
            mcp_server_cost_info: None,
        }
    }

    #[must_use]
    pub fn with_server(
        name: &str,
        server_name: &str,
        arguments: &ToolArguments,
        session_id: Option<String>,
        server: &MCPServer,
    ) -> Self {
        let info = server
            .fields
            .mcp_info
            .as_ref()
            .and_then(|info| serde_json::to_value(info).ok());
        let namespaced_tool_name = if server_name.is_empty() {
            name.to_owned()
        } else {
            format!("{server_name}/{name}")
        };
        Self {
            name: name.to_owned(),
            arguments: arguments.clone(),
            mcp_server_name: info_text(info.as_ref(), "server_name"),
            mcp_server_logo_url: info_text(info.as_ref(), "logo_url"),
            namespaced_tool_name,
            mcp_session_id: session_id,
            mcp_auth_mode: server.fields.auth_type,
            mcp_server_resource: redact_mcp_resource_url(server.fields.url.as_deref()),
            mcp_server_cost_info: info.and_then(|value| value.get("mcp_server_cost_info").cloned()),
        }
    }
}

// LiteLLM stores (server.mcp_info or {}).get("mcp_server_cost_info") on the logging call
#[must_use]
pub fn mcp_server_cost_info(server: &MCPServer) -> Option<JsonValue> {
    let info = server
        .fields
        .mcp_info
        .as_ref()
        .and_then(|info| serde_json::to_value(info).ok())?;
    info.get("mcp_server_cost_info").cloned()
}

fn info_text(info: Option<&JsonValue>, key: &str) -> Option<String> {
    match info?.get(key)? {
        JsonValue::String(text) => Some(text.clone()),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_) => None,
    }
}

// LiteLLM's _mcp_session_id_from_headers: case-insensitive, and an empty value means stateless
#[must_use]
pub fn mcp_session_id_from_headers(raw_headers: &RawHeaders) -> Option<String> {
    let exposed: Vec<(String, String)> = raw_headers
        .iter()
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect();
    session_id(&exposed)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

#[must_use]
pub fn sanitized_request_data(request_data: &RequestData) -> RequestData {
    request_data
        .iter()
        .filter(|(key, _value)| !CREDENTIAL_REQUEST_FIELDS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

// The exception a failure row is built from; Python passes the live exception and its traceback
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallFailure {
    pub error_type: String,
    pub message: String,
    pub traceback: String,
}

impl CallFailure {
    #[must_use]
    pub fn new(error_type: &str, message: &str, traceback: &str) -> Self {
        Self {
            error_type: error_type.to_owned(),
            message: message.to_owned(),
            traceback: traceback.to_owned(),
        }
    }
}

#[derive(Serialize)]
struct MismatchDetail<'detail> {
    error: &'detail str,
    message: String,
}

// LiteLLM's tool_server_mismatch body: the tool's owner and the server the request named disagree
#[must_use]
pub fn tool_server_mismatch(tool: &str, tool_server: &str, requested_server: &str) -> JsonValue {
    let detail = MismatchDetail {
        error: "tool_server_mismatch",
        message: format!(
            "Tool '{tool}' belongs to MCP server '{tool_server}' but request specified server_id for '{requested_server}'."
        ),
    };
    serde_json::to_value(detail).unwrap_or(JsonValue::Null)
}
