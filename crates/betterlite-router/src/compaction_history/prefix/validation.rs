use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::compaction_history::error::RequestValidationError;

type Fields = IndexMap<String, Json>;

const REQUIRED_FIELDS: [(&str, &[&str]); 30] = [
    ("message", &["content", "role"]),
    ("function_call", &["arguments", "call_id", "name", "type"]),
    ("custom_tool_call", &["call_id", "input", "name", "type"]),
    ("function_call_output", &["call_id", "output", "type"]),
    ("custom_tool_call_output", &["call_id", "output", "type"]),
    (
        "computer_call",
        &["call_id", "id", "pending_safety_checks", "status", "type"],
    ),
    ("computer_call_output", &["call_id", "output", "type"]),
    ("file_search_call", &["id", "queries", "status", "type"]),
    ("web_search_call", &["action", "id", "status", "type"]),
    ("tool_search_call", &["arguments", "type"]),
    ("tool_search_output", &["tools", "type"]),
    ("additional_tools", &["role", "tools", "type"]),
    ("reasoning", &["id", "summary", "type"]),
    ("compaction", &["encrypted_content", "type"]),
    ("image_generation_call", &["id", "result", "status", "type"]),
    (
        "code_interpreter_call",
        &["code", "container_id", "id", "outputs", "status", "type"],
    ),
    (
        "local_shell_call",
        &["action", "call_id", "id", "status", "type"],
    ),
    ("local_shell_call_output", &["id", "output", "type"]),
    ("shell_call", &["action", "call_id", "type"]),
    ("shell_call_output", &["call_id", "output", "type"]),
    (
        "apply_patch_call",
        &["call_id", "operation", "status", "type"],
    ),
    ("apply_patch_call_output", &["call_id", "status", "type"]),
    ("mcp_list_tools", &["id", "server_label", "tools", "type"]),
    (
        "mcp_approval_request",
        &["arguments", "id", "name", "server_label", "type"],
    ),
    (
        "mcp_approval_response",
        &["approval_request_id", "approve", "type"],
    ),
    (
        "mcp_call",
        &["arguments", "id", "name", "server_label", "type"],
    ),
    ("compaction_trigger", &["type"]),
    ("item_reference", &["id"]),
    ("program", &["call_id", "code", "fingerprint", "id", "type"]),
    (
        "program_output",
        &["call_id", "id", "result", "status", "type"],
    ),
];

fn field_missing(fields: &Fields, kind: &str, field: &str) -> bool {
    let nullable = matches!(
        (kind, field),
        ("tool_search_call", "arguments")
            | ("code_interpreter_call", "code" | "outputs")
            | ("image_generation_call", "result")
    );
    match fields.get(field) {
        None => true,
        Some(Json::Null) => !nullable,
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            false
        }
    }
}

fn validate_untyped(position: usize, fields: &Fields) -> Result<(), RequestValidationError> {
    if !field_missing(fields, "item_reference", "id") {
        return Ok(());
    }
    for field in ["content", "role"] {
        if field_missing(fields, "message", field) {
            return Err(RequestValidationError::MissingField {
                position,
                kind: "message",
                field,
            });
        }
    }
    Ok(())
}

fn validate_item(position: usize, fields: &Fields) -> Result<(), RequestValidationError> {
    let kind = match fields.get("type") {
        None => return validate_untyped(position, fields),
        Some(Json::Text(text)) => text.as_str(),
        Some(
            Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::Text(_)
            | Json::List(_)
            | Json::Object(_),
        ) => {
            return Err(RequestValidationError::TypeNotText { position });
        }
    };
    let Some((name, required)) = REQUIRED_FIELDS
        .iter()
        .find_map(|(name, names)| (*name == kind).then_some((*name, *names)))
    else {
        return Err(RequestValidationError::UnknownType {
            position,
            kind: kind.to_owned(),
        });
    };
    for &field in required {
        if field_missing(fields, name, field) {
            return Err(RequestValidationError::MissingField {
                position,
                kind: name,
                field,
            });
        }
    }
    Ok(())
}

pub(crate) fn validate_input_items(items: &[Json]) -> Result<(), RequestValidationError> {
    for (position, item) in items.iter().enumerate() {
        if let Json::Object(fields) = item {
            validate_item(position, fields)?;
        }
    }
    Ok(())
}
