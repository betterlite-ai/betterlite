use std::io::Write;

use indexmap::IndexMap;

use crate::pipeline::json_value::JsonValue;
use crate::records::JsonObject;

const GREEN: &str = "\x1b[92m";
const BLUE: &str = "\x1b[94m";
const YELLOW: &str = "\x1b[93m";
const RESET: &str = "\x1b[0m";
const UNKNOWN_POLICY: &str = "unknown";

// _print_policies_on_startup writes LiteLLM's table, color codes and blank lines included
pub fn print_policies_on_startup<Writer>(
    out: &mut Writer,
    policies_config: &IndexMap<String, JsonValue>,
    policy_attachments_config: Option<&[JsonValue]>,
) -> std::io::Result<()>
where
    Writer: Write,
{
    writeln!(
        out,
        "{GREEN}\nLiteLLM Policy Engine: Loaded {} policies{RESET}\n",
        policies_config.len()
    )?;
    for (policy_name, policy) in policies_config {
        print_policy(out, policy_name, policy)?;
    }
    match policy_attachments_config.filter(|values| !values.is_empty()) {
        Some(attachments) => print_attachments(out, attachments)?,
        None => writeln!(
            out,
            "\n{YELLOW}Warning: No policy_attachments configured. Policies will not be applied to any requests.{RESET}"
        )?,
    }
    writeln!(out)
}

fn print_policy<Writer>(
    out: &mut Writer,
    policy_name: &str,
    policy: &JsonValue,
) -> std::io::Result<()>
where
    Writer: Write,
{
    let fields = object_fields(policy);
    let inherit = fields
        .and_then(|object| text_field(object, "inherit"))
        .filter(|parent| !parent.is_empty());
    let suffix = inherit.map_or_else(String::new, |parent| format!(" (inherits: {parent})"));
    writeln!(out, "{BLUE}  - {policy_name}{suffix}{RESET}")?;
    let description = fields
        .and_then(|object| text_field(object, "description"))
        .filter(|text| !text.is_empty());
    if let Some(text) = description {
        writeln!(out, "      description: {text}")?;
    }
    if let Some(guardrails) = fields
        .and_then(|object| object.get("guardrails"))
        .and_then(object_fields)
    {
        for (label, name) in [("guardrails.add", "add"), ("guardrails.remove", "remove")] {
            if let Some(items) = guardrails.get(name).and_then(string_array)
                && !items.is_empty()
            {
                writeln!(out, "      {label}: {}", list_text(&items))?;
            }
        }
    }
    let condition = fields
        .and_then(|object| object.get("condition"))
        .and_then(object_fields)
        .filter(|object| !object.is_empty());
    if let Some(model) = condition
        .and_then(|object| object.get("model"))
        .and_then(model_text)
    {
        writeln!(out, "      condition.model: {model}")?;
    }
    Ok(())
}

fn print_attachments<Writer>(out: &mut Writer, attachments: &[JsonValue]) -> std::io::Result<()>
where
    Writer: Write,
{
    writeln!(
        out,
        "\n{YELLOW}Policy Attachments: {} attachment(s){RESET}",
        attachments.len()
    )?;
    for attachment in attachments {
        let fields = object_fields(attachment);
        let policy = fields
            .and_then(|object| text_field(object, "policy"))
            .unwrap_or(UNKNOWN_POLICY);
        let mut parts = Vec::new();
        if fields.and_then(|object| text_field(object, "scope")) == Some("*") {
            parts.push("scope=* (global)".to_owned());
        }
        for name in ["teams", "keys", "models"] {
            if let Some(items) = fields
                .and_then(|object| object.get(name))
                .and_then(string_array)
                .filter(|items| !items.is_empty())
            {
                parts.push(format!("{name}={}", list_text(&items)));
            }
        }
        let scope = if parts.is_empty() {
            "all".to_owned()
        } else {
            parts.join(", ")
        };
        writeln!(out, "  - {policy} -> {scope}")?;
    }
    Ok(())
}

const fn object_fields(value: &JsonValue) -> Option<&JsonObject> {
    match value {
        JsonValue::Object(fields) => Some(fields),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => None,
    }
}

fn text_field<'fields>(fields: &'fields JsonObject, name: &str) -> Option<&'fields str> {
    match fields.get(name) {
        Some(JsonValue::String(text)) => Some(text.as_str()),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => None,
    }
}

fn string_array(value: &JsonValue) -> Option<Vec<&str>> {
    match value {
        JsonValue::Array(items) => Some(items.iter().filter_map(string_item).collect()),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Object(_) => None,
    }
}

const fn string_item(value: &JsonValue) -> Option<&str> {
    match value {
        JsonValue::String(text) => Some(text.as_str()),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_) => None,
    }
}

fn model_text(value: &JsonValue) -> Option<String> {
    match value {
        JsonValue::String(model) if !model.is_empty() => Some(model.clone()),
        JsonValue::Array(items) => {
            let names: Vec<&str> = items.iter().filter_map(string_item).collect();
            if names.is_empty() {
                None
            } else {
                Some(list_text(&names))
            }
        }
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Object(_)
        | JsonValue::String(_) => None,
    }
}

fn list_text(items: &[&str]) -> String {
    let mut quoted = Vec::new();
    for item in items {
        quoted.push(format!("'{item}'"));
    }
    format!("[{}]", quoted.join(", "))
}
