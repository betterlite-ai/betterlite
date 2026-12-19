use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_mcp_selection::tools::McpToolConfig;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;

pub(super) fn tools_array(data: &JsonMap) -> Option<&[JsonValue]> {
    let Some(JsonValue::Array(tools)) = data.get("tools") else {
        return None;
    };
    if tools.is_empty() {
        return None;
    }
    Some(tools)
}

pub(super) fn mcp_config(tool: &JsonValue) -> McpToolConfig {
    let fields = tool.as_object();
    McpToolConfig {
        kind: text_field(fields, "type"),
        server_url: text_field(fields, "server_url"),
        allowed_tools: None,
        authorization: None,
        headers: None,
        extra: IndexMap::new(),
    }
}

fn text_field(fields: Option<&JsonMap>, key: &str) -> Option<String> {
    fields
        .and_then(|object| object.get(key))
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

pub(super) fn is_mcp_reference(tool: &JsonValue) -> bool {
    tool.as_object()
        .and_then(|fields| fields.get("type"))
        .and_then(JsonValue::as_str)
        == Some("mcp")
}

pub(super) fn is_native_function_tool(tool: &JsonValue) -> bool {
    let Some(fields) = tool.as_object() else {
        return false;
    };
    if fields.get("type").and_then(JsonValue::as_str) != Some("function") {
        return false;
    }
    fields.get("function").is_some_and(JsonValue::is_object)
        || fields.get("name").is_some_and(JsonValue::is_string)
}

pub(super) fn tool_name(tool: &JsonValue) -> &str {
    tool.as_object()
        .and_then(|fields| fields.get("name"))
        .and_then(JsonValue::as_str)
        .unwrap_or("")
}

pub(super) fn metadata_variable_name(data: &JsonMap) -> &'static str {
    if data.contains_key("litellm_metadata") {
        "litellm_metadata"
    } else {
        "metadata"
    }
}

pub(super) fn names_csv(names: &[String]) -> String {
    let mut csv = String::new();
    for name in names {
        if name.is_empty() {
            continue;
        }
        if !csv.is_empty() {
            csv.push(',');
        }
        csv.push_str(name);
    }
    csv
}

pub(super) fn narrow(
    tools: &[JsonValue],
    routes: &[bool],
    selected_names: &[String],
) -> Vec<JsonValue> {
    let mut narrowed = Vec::with_capacity(tools.len());
    for (index, tool) in tools.iter().enumerate() {
        let is_proxied = routes.get(index).copied().unwrap_or(false);
        match tool.as_object().filter(|_fields| is_proxied) {
            Some(fields) => narrowed.push(narrowed_tool(fields, selected_names)),
            None => narrowed.push(tool.clone()),
        }
    }
    narrowed
}

fn narrowed_tool(fields: &JsonMap, selected_names: &[String]) -> JsonValue {
    let mut narrowed = fields.clone();
    let names: Vec<JsonValue> = selected_names
        .iter()
        .cloned()
        .map(JsonValue::String)
        .collect();
    narrowed.insert("allowed_tools".to_owned(), JsonValue::Array(names));
    JsonValue::Object(narrowed)
}
