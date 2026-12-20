use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::tool_records::records::{
    LiteLLMToolTableRow, ToolDiscoveryUser, ToolInputPolicy, ToolOutputPolicy,
    ToolPolicyOverrideRow,
};
use betterlite_server_management::key_policy_fields::{microsecond_precision, zulu_datetime};
use serde::Serialize;

// A tool row as FastAPI's response_model serializes it: pydantic writes a UTC datetime with Z and six fraction digits when microseconds are present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolRowPayload {
    pub tool_id: String,
    pub tool_name: String,
    pub origin: Option<String>,
    pub input_policy: ToolInputPolicy,
    pub output_policy: ToolOutputPolicy,
    pub call_count: i64,
    pub assignments: Option<BTreeMap<String, JsonData>>,
    pub key_hash: Option<String>,
    pub team_id: Option<String>,
    pub key_alias: Option<String>,
    pub user_agent: Option<String>,
    pub user: Option<ToolDiscoveryUser>,
    pub last_used_at: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
}

impl From<LiteLLMToolTableRow> for ToolRowPayload {
    fn from(row: LiteLLMToolTableRow) -> Self {
        Self {
            tool_id: row.tool_id,
            tool_name: row.tool_name,
            origin: row.origin,
            input_policy: row.input_policy,
            output_policy: row.output_policy,
            call_count: row.call_count,
            assignments: row.assignments,
            key_hash: row.key_hash,
            team_id: row.team_id,
            key_alias: row.key_alias,
            user_agent: row.user_agent,
            user: row.user,
            last_used_at: row
                .last_used_at
                .map(|timestamp| zulu_datetime(microsecond_precision(timestamp.utc()))),
            created_at: row
                .created_at
                .map(|timestamp| zulu_datetime(microsecond_precision(timestamp.utc()))),
            updated_at: row
                .updated_at
                .map(|timestamp| zulu_datetime(microsecond_precision(timestamp.utc()))),
            created_by: row.created_by,
            updated_by: row.updated_by,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolListPayload {
    pub tools: Vec<ToolRowPayload>,
    pub total: i64,
}

// LiteLLM builds every override with created_at and updated_at unset, so the stored row keeps its nulls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolDetailPayload {
    pub tool: ToolRowPayload,
    pub overrides: Vec<ToolPolicyOverrideRow>,
}
