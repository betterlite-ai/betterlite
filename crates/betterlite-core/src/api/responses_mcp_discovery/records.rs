use std::collections::BTreeMap;

use betterlite_logging::logging_metadata::params::MetadataMap;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::api::responses_mcp_selection::records::{
    McpPermissionContext, ParentParams, ProxyServerRequest, SelectionDiagnostic, SelectionSettings,
};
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
pub struct MetadataBucket<Auth> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_api_key_auth: Option<Auth>,
    #[serde(flatten)]
    pub fields: MetadataMap,
}

// The kwargs MCPRequestContext.resolve reads, with the auth hoisted out of the metadata buckets.
#[derive(Debug, Clone, Deserialize)]
pub struct DiscoveryRequest<Auth> {
    #[serde(default)]
    pub secret_fields: Option<JsonValue>,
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
#[derive(Debug, Clone)]
pub struct McpRequestContext<Auth> {
    pub user_api_key_auth: Option<Auth>,
    pub headers: McpHeaders,
    pub request_tags: Vec<Json>,
    pub litellm_trace_id: Option<String>,
    pub litellm_call_id: Option<String>,
    pub guardrail_context: GuardrailContext,
}

#[derive(Debug, Clone, Deserialize)]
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
pub struct ResponsesMcpOpenAiDiscoveryResult<Auth> {
    pub discovery: ResponsesMcpDiscoveryResult<Auth>,
    pub openai_tools: Vec<McpOpenAiTool>,
}
