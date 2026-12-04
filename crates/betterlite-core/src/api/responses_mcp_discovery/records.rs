use std::collections::BTreeMap;
use std::fmt;

use betterlite_logging::logging_metadata::params::MetadataMap;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};

use crate::api::responses_mcp_selection::records::{
    McpPermissionContext, ParentParams, ProxyServerRequest, SelectionDiagnostic, SelectionSettings,
};
use crate::api::responses_mcp_selection::secrets::SecretValue;
use crate::api::responses_mcp_selection::tools::McpToolConfig;
use crate::api::responses_parameters::mcp_headers::McpHeaders;

use super::transform::McpOpenAiTool;

// The resolved settings this slice reads: the client-side auth header name and the tag switches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverySettings {
    pub header_name: String,
    #[serde(default)]
    pub tags: SelectionSettings,
}

// A request's metadata or litellm_metadata bucket, whose one typed key is the principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound(deserialize = "Auth: serde::Deserialize<'de>"))]
pub struct MetadataBucket<Auth> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_api_key_auth: Option<Auth>,
    #[serde(flatten)]
    pub fields: MetadataMap,
}

// The client headers the gateway marks secret; a header value is a credential from the moment it arrives.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SecretFields {
    #[serde(default)]
    pub raw_headers: Option<BTreeMap<String, SecretValue>>,
}

impl SecretFields {
    // extract_mcp_headers reads header text, so the plain form is built only where it is consumed.
    #[must_use]
    pub fn view(&self) -> JsonValue {
        let mut fields = IndexMap::new();
        if let Some(raw_headers) = &self.raw_headers {
            let headers: IndexMap<String, JsonValue> = raw_headers
                .iter()
                .map(|(name, value)| {
                    (
                        name.clone(),
                        JsonValue::Text(value.expose_secret().to_owned()),
                    )
                })
                .collect();
            fields.insert("raw_headers".to_owned(), JsonValue::Object(headers));
        }
        JsonValue::Object(fields)
    }
}

// The kwargs MCPRequestContext.resolve reads, with the auth hoisted out of the metadata buckets.
#[derive(Debug, Clone, Deserialize)]
#[serde(bound(deserialize = "Auth: serde::Deserialize<'de>"))]
pub struct DiscoveryRequest<Auth> {
    #[serde(default)]
    pub secret_fields: Option<SecretFields>,
    #[serde(default)]
    pub user_api_key_auth: Option<Auth>,
    #[serde(default)]
    pub metadata: Option<MetadataBucket<Auth>>,
    #[serde(default)]
    pub litellm_metadata: Option<MetadataBucket<Auth>>,
    #[serde(default)]
    pub litellm_params: Option<ParentParams>,
    #[serde(default)]
    pub proxy_server_request: Option<ProxyServerRequest>,
    #[serde(default)]
    pub litellm_trace_id: Option<String>,
    #[serde(default)]
    pub litellm_call_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub guardrails: Option<Vec<Json>>,
    #[serde(default)]
    pub guardrail_config: Option<IndexMap<String, Json>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuardrailContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub metadata: IndexMap<String, Json>,
}

// Everything a gateway handler must forward to MCP tool listing and execution.
#[derive(Clone)]
pub struct McpRequestContext<Auth> {
    pub user_api_key_auth: Option<Auth>,
    pub headers: McpHeaders,
    pub request_tags: Vec<Json>,
    pub litellm_trace_id: Option<String>,
    pub litellm_call_id: Option<String>,
    pub guardrail_context: GuardrailContext,
}

// The raw headers are credentials once they arrive, so Debug names them without their values.
impl<Auth> fmt::Debug for McpRequestContext<Auth>
where
    Auth: fmt::Debug,
{
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpRequestContext")
            .field("user_api_key_auth", &self.user_api_key_auth)
            .field("auth_header", &self.headers.auth_header)
            .field("server_auth_headers", &self.headers.server_auth_headers)
            .field("oauth2_headers", &self.headers.oauth2_headers)
            .field(
                "raw_headers",
                &self.headers.raw_headers.as_ref().map(|_| "[REDACTED]"),
            )
            .field("request_tags", &self.request_tags)
            .field("litellm_trace_id", &self.litellm_trace_id)
            .field("litellm_call_id", &self.litellm_call_id)
            .field("guardrail_context", &self.guardrail_context)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(bound(deserialize = "Auth: serde::Deserialize<'de>"))]
pub struct ResponsesMcpDiscoveryInput<Auth> {
    pub request: DiscoveryRequest<Auth>,
    #[serde(default)]
    pub tools: Vec<McpToolConfig>,
    #[serde(default)]
    pub gateway_tools: Vec<McpToolConfig>,
    #[serde(default)]
    pub permission_context: Option<McpPermissionContext>,
}

#[derive(Debug)]
pub struct ResponsesMcpDiscoveryResult<Auth> {
    pub context: McpRequestContext<Auth>,
    pub tools: Vec<McpTool>,
    pub tool_server_map: BTreeMap<String, String>,
    pub allowed_server_names: Vec<String>,
    pub permission_context: Option<McpPermissionContext>,
    pub permissions_applied: bool,
    pub diagnostics: Vec<SelectionDiagnostic>,
}

#[derive(Debug)]
pub struct OpenAiDiscoveryResult<Auth> {
    pub discovery: ResponsesMcpDiscoveryResult<Auth>,
    pub openai_tools: Vec<McpOpenAiTool>,
}
