use axum::http::StatusCode;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_mcp::oauth_identity_binding::BindingDenied;
use betterlite_mcp::oauth_state::token_rules::TokenValidationFailure;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::mcp::oauth_routes::ports::FlowError;

// The upstream body as the crates that compare and persist it read it.
pub(super) fn stored_value(value: &Json) -> JsonValue {
    match value {
        Json::Null => JsonValue::Null,
        Json::Bool(flag) => JsonValue::Bool(*flag),
        Json::Number(number) => JsonValue::Number(number.clone()),
        Json::Text(text) => JsonValue::String(text.clone()),
        Json::List(items) => JsonValue::Array(items.iter().map(stored_value).collect()),
        Json::Object(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), stored_value(value)))
                .collect(),
        ),
    }
}

// _validate_token_response's 403 detail (L595-L615).
pub(super) fn validation_rejection(failure: TokenValidationFailure) -> FlowError {
    let mut detail = IndexMap::new();
    detail.insert(
        "error".to_owned(),
        Json::Text("token_validation_failed".to_owned()),
    );
    detail.insert("server_id".to_owned(), Json::Text(failure.server_id));
    detail.insert("field".to_owned(), Json::Text(failure.field));
    detail.insert("message".to_owned(), Json::Text(failure.message));
    FlowError {
        status: StatusCode::FORBIDDEN,
        detail: Json::Object(detail),
    }
}

// B10066's five-key detail: the identity-binding refusal reaches the client with nothing stored.
pub(super) fn binding_rejection(denied: BindingDenied) -> FlowError {
    let denial = denied.detail();
    let mut detail = IndexMap::new();
    detail.insert(
        "error".to_owned(),
        Json::Text(denial.error.as_str().to_owned()),
    );
    detail.insert(
        "error_description".to_owned(),
        Json::Text(denial.error_description.to_owned()),
    );
    detail.insert(
        "server_id".to_owned(),
        Json::Text(denial.server_id.to_owned()),
    );
    detail.insert(
        "credential_owner".to_owned(),
        Json::Text(denial.credential_owner.to_owned()),
    );
    detail.insert(
        "credential_stored".to_owned(),
        Json::Bool(denial.credential_stored),
    );
    FlowError {
        status: denied.status(),
        detail: Json::Object(detail),
    }
}

mod tests;
