use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_tool_selection::McpToolCall;

// the Anthropic block type the loop executes and the message keys it rebuilds
pub(super) const TOOL_USE: &str = "tool_use";
const TOOL_RESULT: &str = "tool_result";
const ROLE: &str = "role";
const CONTENT: &str = "content";
const TYPE: &str = "type";

// _get_response_content: a non-list content yields no blocks, and blocks that are not objects are dropped
#[must_use]
pub(super) fn response_content(response: &Json) -> Vec<Json> {
    match response {
        Json::Object(fields) => match fields.get(CONTENT) {
            Some(Json::List(blocks)) => blocks
                .iter()
                .filter(|block| matches!(block, Json::Object(_)))
                .cloned()
                .collect(),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_),
            )
            | None => Vec::new(),
        },
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => Vec::new(),
    }
}

// _get_stop_reason: only a string stop_reason counts
#[must_use]
pub(super) fn stop_reason(response: &Json) -> Option<&str> {
    match response {
        Json::Object(fields) => match fields.get("stop_reason") {
            Some(Json::Text(reason)) => Some(reason.as_str()),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => None,
        },
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}

// _extract_tool_use_blocks, each block as the call detail extractor reads it
#[must_use]
pub(super) fn tool_use_calls(response: &Json) -> Vec<McpToolCall> {
    response_content(response)
        .into_iter()
        .filter_map(as_tool_call)
        .collect()
}

fn as_tool_call(block: Json) -> Option<McpToolCall> {
    let Json::Object(entries) = block else {
        return None;
    };
    if !matches!(entries.get(TYPE), Some(Json::Text(kind)) if kind == TOOL_USE) {
        return None;
    }
    Some(McpToolCall::Fields(entries.into_iter().collect()))
}

// the assistant turn the loop appends: the whole content list as the model emitted it
#[must_use]
pub(super) fn assistant_message(response: &Json) -> Json {
    let mut fields = IndexMap::new();
    fields.insert(ROLE.to_owned(), Json::Text("assistant".to_owned()));
    fields.insert(CONTENT.to_owned(), Json::List(response_content(response)));
    Json::Object(fields)
}

// _build_tool_result_message: one tool_result block per executed call, with its text result
#[must_use]
pub(super) fn tool_result_message(results: &[McpToolResult]) -> Json {
    let mut blocks = Vec::with_capacity(results.len());
    for result in results {
        blocks.push(tool_result_block(result));
    }
    let mut fields = IndexMap::new();
    fields.insert(ROLE.to_owned(), Json::Text("user".to_owned()));
    fields.insert(CONTENT.to_owned(), Json::List(blocks));
    Json::Object(fields)
}

fn tool_result_block(result: &McpToolResult) -> Json {
    let mut fields = IndexMap::new();
    fields.insert(TYPE.to_owned(), Json::Text(TOOL_RESULT.to_owned()));
    fields.insert(
        "tool_use_id".to_owned(),
        Json::Text(result.tool_call_id.clone().unwrap_or_default()),
    );
    fields.insert(CONTENT.to_owned(), Json::Text(result.result.clone()));
    Json::Object(fields)
}
