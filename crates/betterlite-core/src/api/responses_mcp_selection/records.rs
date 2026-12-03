use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_mcp::tools::schemas::McpTool;
use serde::ser::{SerializeStruct as _, Serializer};
use serde::{Deserialize, Serialize};

use crate::api::request_model_overrides::diagnostics::DiagnosticLevel;

use super::tools::{McpToolConfig, SplitMcpTools};

// _apply_toolset_permissions names the row it creates for a key with no object_permission
pub const TOOLSET_SCOPE_ID: &str = "toolset-scope";

// LiteLLM's MCP_TOOL_PREFIX_SEPARATOR and LITELLM_USE_SHORT_MCP_TOOL_PREFIX, plus the two tag switches
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SelectionSettings {
    pub separator: String,
    pub short_prefix_enabled: bool,
    pub disable_user_agent_tags: bool,
    pub extra_spend_tag_headers: Vec<String>,
}

impl Default for SelectionSettings {
    fn default() -> Self {
        Self {
            separator: "-".to_owned(),
            short_prefix_enabled: false,
            disable_user_agent_tags: false,
            extra_spend_tag_headers: Vec::new(),
        }
    }
}

// the object_permission and mcp_explicit_grants_only fields the toolset stage reads and writes
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPermissionContext {
    #[serde(default)]
    pub object_permission: Option<LiteLLMObjectPermissionTable>,
    #[serde(default)]
    pub explicit_grants_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagsMetadata {
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyServerRequest {
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentParams {
    #[serde(default)]
    pub metadata: Option<TagsMetadata>,
    #[serde(default)]
    pub litellm_metadata: Option<TagsMetadata>,
    #[serde(default)]
    pub proxy_server_request: Option<ProxyServerRequest>,
}

// the parent kwargs _get_parent_request_tags reads: either a full kwargs or its own litellm_params
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentRequest {
    #[serde(default)]
    pub litellm_params: Option<ParentParams>,
    #[serde(default)]
    pub metadata: Option<TagsMetadata>,
    #[serde(default)]
    pub litellm_metadata: Option<TagsMetadata>,
    #[serde(default)]
    pub proxy_server_request: Option<ProxyServerRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionDiagnostic {
    pub level: DiagnosticLevel,
    pub message: String,
}

impl SelectionDiagnostic {
    #[must_use]
    pub fn debug(message: String) -> Self {
        Self {
            level: DiagnosticLevel::Debug,
            message,
        }
    }
}

impl Serialize for SelectionDiagnostic {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut record = serializer.serialize_struct("SelectionDiagnostic", 2)?;
        record.serialize_field("level", self.level.as_str())?;
        record.serialize_field("message", &self.message)?;
        record.end()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponsesMcpSelectionInput {
    #[serde(default)]
    pub tools: Vec<McpToolConfig>,
    #[serde(default)]
    pub fetched_tools: Vec<McpTool>,
    #[serde(default)]
    pub allowed_servers: Vec<String>,
    #[serde(default)]
    pub resolved_toolset_ids: Vec<String>,
    #[serde(default)]
    pub resolved_mcp_servers: Vec<String>,
    #[serde(default)]
    pub permission_context: Option<McpPermissionContext>,
    #[serde(default)]
    pub parent_request: Option<ParentRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResponsesMcpSelectionResult {
    pub served: Vec<String>,
    pub should_use_gateway: bool,
    pub routes: Vec<bool>,
    pub split: SplitMcpTools,
    pub request_tags: Vec<String>,
    pub permission_context: Option<McpPermissionContext>,
    pub permissions_applied: bool,
    pub filtered_tools: Vec<McpTool>,
    pub deduplicated_tools: Vec<McpTool>,
    pub tool_server_map: BTreeMap<String, String>,
    pub diagnostics: Vec<SelectionDiagnostic>,
}
