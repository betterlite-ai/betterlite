use std::collections::BTreeMap;

use axum::http::header::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::DetailBody;
use serde::Serialize;

use crate::api::mcp_rest_tools::reply::ToolListReply;

#[derive(Serialize)]
pub(super) struct ParameterDetail<'detail> {
    pub(super) error: &'static str,
    pub(super) message: &'detail str,
}

// The 500 body every unexpected MCP tool call error is wrapped in
pub(super) fn internal_reply(message: &str) -> ToolListReply {
    let prefixed = format!("An unexpected error occurred: {message}");
    let detail = ParameterDetail {
        error: "internal_server_error",
        message: &prefixed,
    };
    ToolListReply::json(500, &DetailBody { detail: &detail })
}

pub(super) fn header_map(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}

pub(super) fn detail_message(detail: &JsonValue) -> String {
    match detail {
        JsonValue::String(text) => text.clone(),
        other @ (JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_)) => other.to_string(),
    }
}
