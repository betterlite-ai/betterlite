use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_secrets::secret_codec::CALLBACK_VAR_ENCRYPTED_PREFIX;
use betterlite_server_management::team_callback_policy::error::HttpFailure;
use betterlite_server_management::team_callbacks::delete::DeleteOutcome;
use betterlite_server_management::team_callbacks::error::CallbackFailure;
use serde_json::{Value, json};

pub(super) enum Outcome {
    Added(Box<LiteLLMTeamTable>),
    Deleted(Box<DeleteOutcome>),
}

// one wire observation: the status, the body its handler sends, and the metadata left in the store
pub(super) fn project(
    team_id: &str,
    outcome: Result<Outcome, CallbackFailure>,
    metadata: Value,
) -> Value {
    let (status, body) = match outcome {
        Ok(Outcome::Added(row)) => (200_u16, add_body(team_id, &row)),
        Ok(Outcome::Deleted(deleted)) => (200_u16, delete_body(team_id, &deleted)),
        Err(failure) => failure_body(&failure),
    };
    json!({"status": status, "body": body, "metadata": normalize(metadata)})
}

fn add_body(team_id: &str, row: &LiteLLMTeamTable) -> Value {
    let logging = row
        .fields
        .base
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("logging"));
    let observed = normalize(serde_json::to_value(logging).unwrap_or(Value::Null));
    json!({
        "status": "success",
        "data": {"team_id": team_id, "logging": observed},
    })
}

fn delete_body(team_id: &str, deleted: &DeleteOutcome) -> Value {
    let data = json!({
        "team_id": team_id,
        "success_callbacks": deleted.success_callbacks,
        "failure_callbacks": deleted.failure_callbacks,
    });
    json!({
        "status": "success",
        "message": deleted.message,
        "data": data,
    })
}

fn failure_body(failure: &CallbackFailure) -> (u16, Value) {
    match failure {
        CallbackFailure::Http(HttpFailure { status, detail }) => {
            (status.as_u16(), json!({"detail": detail}))
        }
        CallbackFailure::Proxy { message } => {
            let (error_type, param) = failure
                .proxy_fields()
                .unwrap_or(("bad_request_error", "callback_name"));
            (
                400,
                json!({"error": {"message": message, "type": error_type, "param": param, "code": "400"}}),
            )
        }
        CallbackFailure::Internal { message, param } => (
            500,
            json!({"error": {"message": message, "type": "internal_server_error", "param": param, "code": "500"}}),
        ),
    }
}

// any stored credential is ciphertext under a random nonce, so both sides stand in one marker
fn normalize(value: Value) -> Value {
    match value {
        Value::String(text) if text.starts_with(CALLBACK_VAR_ENCRYPTED_PREFIX) => {
            Value::String("<encrypted>".to_owned())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(normalize).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, item)| (key, normalize(item)))
                .collect(),
        ),
        other @ (Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) => other,
    }
}
