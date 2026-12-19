use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_server_management::key_info::info::{
    KeyInfoError, KeyInfoResponse, not_found_exception,
};
use serde_json::{Value, json};

pub(super) fn success(response: &KeyInfoResponse) -> Result<Value, Box<HelperError>> {
    let payload = serde_json::to_value(response).or_value_error()?;
    let key = payload.get("key").cloned().unwrap_or(Value::Null);
    let entries = match payload.get("info") {
        Some(Value::Array(items)) => items.iter().map(entry_view).collect(),
        Some(other) => vec![entry_view(other)],
        None => Vec::new(),
    };
    Ok(json!({"key": key, "entries": entries}))
}

fn entry_view(entry: &Value) -> Value {
    match entry {
        Value::Object(fields) => json!({
            "has_token": fields.contains_key("token"),
            "status": fields.get("status").cloned().unwrap_or(Value::Null),
            "user_id": fields.get("user_id").cloned().unwrap_or(Value::Null),
            "key_alias": fields.get("key_alias").cloned().unwrap_or(Value::Null),
            "deleted_by": fields.get("deleted_by").cloned().unwrap_or(Value::Null),
            "model_max_budget_usage": fields
                .get("model_max_budget_usage")
                .cloned()
                .unwrap_or(Value::Null),
            "budget_limits_usage": fields
                .get("budget_limits_usage")
                .cloned()
                .unwrap_or(Value::Null),
        }),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_) => {
            Value::Null
        }
    }
}

pub(super) fn failure(error: &KeyInfoError) -> Value {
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
            "param": Value::Null,
            "code": "403",
        });
    }
    json!({
        "message": error.to_string(),
        "type": "internal_server_error",
        "param": Value::Null,
        "code": "500",
    })
}
