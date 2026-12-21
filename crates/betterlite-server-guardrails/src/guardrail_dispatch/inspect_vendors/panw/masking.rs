use super::super::common::{BTreeMap, GuardrailFailure, GuardrailValue, convert_json};
use betterlite_guardrails::prisma_airs_masking as masking;
pub(crate) fn merge_response(
    target: &mut GuardrailValue,
    model: &masking::Response,
) -> Result<(), GuardrailFailure> {
    let GuardrailValue::Object(target_fields) = target else {
        return Ok(());
    };
    let (Some(choices), Some(GuardrailValue::Array(target_choices))) =
        (model.choices.as_ref(), target_fields.get_mut("choices"))
    else {
        return Ok(());
    };
    for (choice, target_choice) in choices.iter().zip(target_choices.iter_mut()) {
        let (Some(message), GuardrailValue::Object(choice_fields)) =
            (choice.message.as_ref(), target_choice)
        else {
            continue;
        };
        if let Some(GuardrailValue::Object(target_message)) = choice_fields.get_mut("message") {
            merge_message(target_message, message)?;
        }
    }
    Ok(())
}
fn merge_message(
    target: &mut BTreeMap<String, GuardrailValue>,
    message: &masking::MaskedResponseMessage,
) -> Result<(), GuardrailFailure> {
    if let Some(content) = &message.content {
        target.insert("content".to_owned(), convert_json(content)?);
    }
    if let Some(GuardrailValue::Array(target_calls)) = target.get_mut("tool_calls") {
        for (call, target_call) in message.tool_calls.iter().flatten().zip(target_calls) {
            let function = call
                .function
                .as_ref()
                .and_then(|entry| entry.arguments.as_deref());
            if let (Some(raw), GuardrailValue::Object(fields)) = (function, target_call) {
                write_arguments(fields, "function", raw);
            }
        }
    }
    let function = message
        .function_call
        .as_ref()
        .and_then(|entry| entry.arguments.as_deref());
    if let Some(raw) = function {
        write_arguments(target, "function_call", raw);
    }
    Ok(())
}
fn write_arguments(fields: &mut BTreeMap<String, GuardrailValue>, key: &str, raw: &str) {
    let Some(GuardrailValue::Object(function)) = fields.get_mut(key) else {
        return;
    };
    function.insert("arguments".to_owned(), GuardrailValue::Text(raw.to_owned()));
}
