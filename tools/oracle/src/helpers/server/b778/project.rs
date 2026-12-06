use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_server_management::key_info::info::{
    KeyInfoError, KeyInfoResponse, not_found_exception,
};
use serde_json::json;

pub(super) fn success(response: &KeyInfoResponse) -> Result<JsonData, Box<HelperError>> {
    let payload = serde_json::to_value(response).or_value_error()?;
    let key = payload.get("key").cloned().unwrap_or(JsonData::Null);
    let entries = match payload.get("info") {
        Some(JsonData::Array(items)) => items.iter().map(entry_view).collect(),
        Some(other) => vec![entry_view(other)],
        None => Vec::new(),
    };
    Ok(json!({"key": key, "entries": entries}))
}

fn entry_view(entry: &JsonData) -> JsonData {
    match entry {
        JsonData::Object(fields) => json!({
            "has_token": fields.contains_key("token"),
            "status": field(fields, "status"),
            "user_id": field(fields, "user_id"),
            "key_alias": field(fields, "key_alias"),
            "deleted_by": field(fields, "deleted_by"),
            "model_max_budget_usage": field(fields, "model_max_budget_usage"),
            "budget_limits_usage": field(fields, "budget_limits_usage"),
        }),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => JsonData::Null,
    }
}

fn field(fields: &BTreeMap<String, JsonData>, name: &str) -> JsonData {
    fields.get(name).cloned().unwrap_or(JsonData::Null)
}

pub(super) fn failure(error: &KeyInfoError) -> JsonData {
    if matches!(error, KeyInfoError::NotFound) {
        let exception = not_found_exception();
        return json!({
            "message": exception.message,
            "type": exception.error_type,
            "param": exception.param,
            "code": exception.code,
        });
    }
    if matches!(error, KeyInfoError::Forbidden { .. }) {
        return json!({
            "message": error.to_string(),
            "type": "internal_server_error",
            "param": JsonData::Null,
            "code": "403",
        });
    }
    json!({
        "message": error.to_string(),
        "type": "internal_server_error",
        "param": JsonData::Null,
        "code": "500",
    })
}
