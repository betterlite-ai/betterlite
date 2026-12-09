use betterlite_db::tool_records::records::ToolPolicyUpdateRequest;
use betterlite_server_base::json_body::decode_body;
use betterlite_server_management::list_api::plan::query::decode_list_query;

use crate::tool_policy_routes::error::ToolPolicyError;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverrideQuery {
    pub team_id: Option<String>,
    pub key_hash: Option<String>,
}

pub fn decode_tool_policy(bytes: &[u8]) -> Result<ToolPolicyUpdateRequest, ToolPolicyError> {
    match decode_body::<ToolPolicyUpdateRequest>(bytes) {
        Ok(request) => Ok(request),
        Err(error) => Err(ToolPolicyError::from(error)),
    }
}

// FastAPI reads a Query parameter through Starlette's multidict, which keeps the last occurrence of a repeated name.
#[must_use]
pub fn decode_override_query(raw: &[u8]) -> OverrideQuery {
    let query = decode_list_query(raw);
    OverrideQuery {
        team_id: query.last_value.get("team_id").cloned(),
        key_hash: query.last_value.get("key_hash").cloned(),
    }
}
