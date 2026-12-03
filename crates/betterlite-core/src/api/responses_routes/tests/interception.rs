#![cfg(test)]

use betterlite_models::controls::json_value::JsonValue;
use indexmap::IndexMap;

use super::super::interception::{
    FILE_SEARCH_ENTRY, MCP_ENTRY, RefusingInterception, refusal_entry,
};
use crate::api::responses_create::error::InterceptionError;
use crate::api::responses_create::interception::CreateInterception;

fn tool(pairs: &[(&str, JsonValue)]) -> JsonValue {
    JsonValue::Object(
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect(),
    )
}

fn text(value: &str) -> JsonValue {
    JsonValue::Text(value.to_owned())
}

#[test]
fn a_gateway_mcp_tool_is_requested() {
    let interception: &dyn CreateInterception<()> = &RefusingInterception;
    let proxy = tool(&[("type", text("mcp")), ("server_url", text("litellm_proxy"))]);
    assert!(interception.mcp_requested(Some(&[proxy])));
    let path = tool(&[
        ("type", text("mcp")),
        ("server_url", text("https://host.example/mcp/tool")),
    ]);
    assert!(interception.mcp_requested(Some(&[path])));
    let fn_tool = tool(&[("type", text("function")), ("name", text("lookup"))]);
    assert!(!interception.mcp_requested(Some(&[fn_tool])));
    assert!(!interception.mcp_requested(None));
}

#[test]
fn a_tool_url_outside_the_gateway_shape_is_left_to_the_provider() {
    let interception: &dyn CreateInterception<()> = &RefusingInterception;
    let other_path = tool(&[
        ("type", text("mcp")),
        ("server_url", text("https://host.example/other")),
    ]);
    assert!(!interception.mcp_requested(Some(&[other_path])));
    let nested = tool(&[
        ("type", text("mcp")),
        ("server_url", text("https://host.example/mcp/tool/sub")),
    ]);
    assert!(!interception.mcp_requested(Some(&[nested])));
    let plain_http = tool(&[
        ("type", text("mcp")),
        ("server_url", text("http://host.example/mcp/tool")),
    ]);
    assert!(interception.mcp_requested(Some(&[plain_http])));
    let no_scheme = tool(&[("type", text("mcp")), ("server_url", text("host/mcp/tool"))]);
    assert!(!interception.mcp_requested(Some(&[no_scheme])));
    let empty_name = tool(&[
        ("type", text("mcp")),
        ("server_url", text("https://host/mcp/")),
    ]);
    assert!(!interception.mcp_requested(Some(&[empty_name])));
}

#[test]
fn only_the_two_refusal_entries_are_named() {
    let mcp = InterceptionError {
        message: String::from(MCP_ENTRY),
    };
    assert_eq!(refusal_entry(&mcp), Some(MCP_ENTRY));
    let file_search = InterceptionError {
        message: String::from(FILE_SEARCH_ENTRY),
    };
    assert_eq!(refusal_entry(&file_search), Some(FILE_SEARCH_ENTRY));
    let other = InterceptionError {
        message: String::from("something else"),
    };
    assert_eq!(refusal_entry(&other), None);
}
