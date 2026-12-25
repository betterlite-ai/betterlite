use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget as LogTarget;
use betterlite_guardrails::guardrail_message_scope::Object;
pub(super) fn log_field(data: &Object, log: Option<&LogTarget>, keys: &[&str]) -> Option<String> {
    let params = log.and_then(|params_target| params_target.litellm_params.as_ref());
    let detail = log.and_then(|detail_target| detail_target.model_call_params.as_ref());
    for key in keys {
        for fields in [Some(data), params, detail] {
            if let Some(value) = fields.and_then(|map| map.get(*key)).and_then(text_value) {
                return Some(value.to_owned());
            }
        }
    }
    None
}
pub(super) fn text_value(value: &GuardrailValue) -> Option<&str> {
    if let GuardrailValue::Text(text) = value {
        return Some(text);
    }
    None
}
pub(super) const fn object_value(value: &GuardrailValue) -> Option<&Object> {
    if let GuardrailValue::Object(fields) = value {
        Some(fields)
    } else {
        None
    }
}
