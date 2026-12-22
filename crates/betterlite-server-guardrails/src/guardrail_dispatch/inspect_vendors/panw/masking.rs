use betterlite_config::sections::guardrail_identity::item::GuardrailValue as Value;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure as Failure;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::prisma_airs_masking as masking;
use betterlite_guardrails::prisma_airs_masking::MaskedResponseMessage as Masked;

use crate::guardrail_dispatch::scan_vendors::convert;
pub(crate) fn merge_response(target: &mut Value, model: &masking::Response) -> Result<(), Failure> {
    let Value::Object(target_fields) = target else {
        return Ok(());
    };
    let (Some(choices), Some(Value::Array(target_choices))) =
        (model.choices.as_ref(), target_fields.get_mut("choices"))
    else {
        return Ok(());
    };
    for (choice, target_choice) in choices.iter().zip(target_choices.iter_mut()) {
        let (Some(message), Value::Object(choice_fields)) =
            (choice.message.as_ref(), target_choice)
        else {
            continue;
        };
        if let Some(Value::Object(target_message)) = choice_fields.get_mut("message") {
            merge_message(target_message, message)?;
        }
    }
    Ok(())
}
fn merge_message(target: &mut Object, message: &Masked) -> Result<(), Failure> {
    if let Some(content) = &message.content {
        target.insert("content".to_owned(), convert(content)?);
    }
    if let Some(Value::Array(target_calls)) = target.get_mut("tool_calls") {
        for (call, target_call) in message.tool_calls.iter().flatten().zip(target_calls) {
            let function_entry = call.function.as_ref();
            let arguments = function_entry.and_then(|entry| entry.arguments.as_deref());
            if let (Some(raw), Value::Object(fields)) = (arguments, target_call) {
                write_arguments(fields, "function", raw);
            }
        }
    }
    let call_entry = message.function_call.as_ref();
    let function = call_entry.and_then(|callee| callee.arguments.as_deref());
    if let Some(call_raw) = function {
        write_arguments(target, "function_call", call_raw);
    }
    Ok(())
}
fn write_arguments(fields: &mut Object, key: &str, raw: &str) {
    let Some(Value::Object(function)) = fields.get_mut(key) else {
        return;
    };
    function.insert("arguments".to_owned(), Value::Text(raw.to_owned()));
}
