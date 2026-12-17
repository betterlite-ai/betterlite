use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::model_armor::streams::wire::OutputParts;
use betterlite_guardrails::tool_permission::types::mapping_value;

pub(super) fn output_parts(item: &GuardrailValue, index: usize) -> OutputParts {
    let kind = item_text(item, "type");
    if kind == Some("function_call") {
        return tool_parts(item, false, index);
    }
    if kind == Some("custom_tool_call") {
        return tool_parts(item, true, index);
    }
    content_parts(item)
}

fn item_text<'value>(item: &'value GuardrailValue, key: &str) -> Option<&'value str> {
    let GuardrailValue::Text(text) = mapping_value(item, key)? else {
        return None;
    };
    Some(text.as_str())
}

fn degenerate_call_id(call_id: &str) -> bool {
    call_id.strip_prefix("call_").is_some_and(|rest| {
        !rest.is_empty() && rest.chars().all(|character| character.is_numeric())
    })
}

fn tool_id(item: &GuardrailValue) -> String {
    let call_id = item_text(item, "call_id").filter(|value| !value.is_empty());
    let item_id = item_text(item, "id").filter(|value| !value.is_empty());
    if let Some(candidate) = call_id
        && !degenerate_call_id(candidate)
    {
        return candidate.to_owned();
    }
    item_id.or(call_id).unwrap_or_default().to_owned()
}

fn provider_fields(item: &GuardrailValue) -> Option<GuardrailValue> {
    let value = mapping_value(item, "provider_specific_fields")?;
    let GuardrailValue::Object(fields) = value else {
        return None;
    };
    if fields.is_empty() {
        return None;
    }
    Some(value.clone())
}

fn encode_tool_call(call: BTreeMap<String, GuardrailValue>) -> OutputParts {
    match serde_json::to_string(&GuardrailValue::Object(call)) {
        Ok(encoded) => OutputParts {
            texts: Vec::new(),
            encoded_calls: vec![encoded],
        },
        Err(error) => {
            tracing::error!(%error, "Model Armor: a Responses tool call could not be encoded");
            OutputParts::default()
        }
    }
}

fn tool_parts(item: &GuardrailValue, custom: bool, index: usize) -> OutputParts {
    let arguments_key = if custom { "input" } else { "arguments" };
    let arguments = item_text(item, arguments_key).unwrap_or_default();
    let name = item_text(item, "name")
        .filter(|value| !value.is_empty())
        .unwrap_or(if custom { "custom_tool" } else { "" });
    let provider = provider_fields(item);
    let mut function = BTreeMap::new();
    function.insert("name".to_owned(), GuardrailValue::Text(name.to_owned()));
    function.insert(
        "arguments".to_owned(),
        GuardrailValue::Text(arguments.to_owned()),
    );
    if let Some(provider_value) = &provider {
        function.insert(
            "provider_specific_fields".to_owned(),
            provider_value.clone(),
        );
    }
    let mut call = BTreeMap::new();
    call.insert("id".to_owned(), GuardrailValue::Text(tool_id(item)));
    call.insert(
        "type".to_owned(),
        GuardrailValue::Text("function".to_owned()),
    );
    call.insert("function".to_owned(), GuardrailValue::Object(function));
    call.insert(
        "index".to_owned(),
        GuardrailValue::SignedInteger(i64::try_from(index).unwrap_or(i64::MAX)),
    );
    if let Some(call_provider) = provider {
        call.insert("provider_specific_fields".to_owned(), call_provider);
    }
    encode_tool_call(call)
}

fn content_parts(item: &GuardrailValue) -> OutputParts {
    let Some(GuardrailValue::Array(content)) = mapping_value(item, "content") else {
        return OutputParts::default();
    };
    let mut texts = Vec::new();
    for part in content {
        if let Some(text) = item_text(part, "text").filter(|value| !value.is_empty()) {
            texts.push(text.to_owned());
        }
    }
    OutputParts {
        texts,
        encoded_calls: Vec::new(),
    }
}
