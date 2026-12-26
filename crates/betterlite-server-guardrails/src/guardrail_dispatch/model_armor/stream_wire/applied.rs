use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;

const APPLIED_KEY: &str = "applied_guardrails";
const METADATA_KEY: &str = "metadata";
const LITELLM_METADATA_KEY: &str = "litellm_metadata";

fn bucket_key(data: &RequestData) -> &'static str {
    if data.contains_key(LITELLM_METADATA_KEY) {
        LITELLM_METADATA_KEY
    } else {
        METADATA_KEY
    }
}

fn applied_list(previous: Option<GuardrailValue>) -> Vec<GuardrailValue> {
    match previous {
        None | Some(GuardrailValue::Null) => Vec::new(),
        Some(GuardrailValue::Array(names)) => names,
        Some(
            GuardrailValue::Boolean(_)
            | GuardrailValue::SignedInteger(_)
            | GuardrailValue::UnsignedInteger(_)
            | GuardrailValue::Decimal(_)
            | GuardrailValue::Text(_)
            | GuardrailValue::Object(_),
        ) => {
            tracing::warn!("Model Armor: replacing an applied_guardrails value that is not a list");
            Vec::new()
        }
    }
}

// LiteLLM's add_guardrail_to_applied_guardrails_header, called before any block
pub(super) fn record(data: &mut RequestData, guardrail_name: &str) {
    let key = bucket_key(data);
    let mut bucket = match data.remove(key) {
        Some(GuardrailValue::Object(fields)) => fields,
        Some(
            GuardrailValue::Null
            | GuardrailValue::Boolean(_)
            | GuardrailValue::SignedInteger(_)
            | GuardrailValue::UnsignedInteger(_)
            | GuardrailValue::Decimal(_)
            | GuardrailValue::Text(_)
            | GuardrailValue::Array(_),
        )
        | None => BTreeMap::new(),
    };
    let mut applied = applied_list(bucket.remove(APPLIED_KEY));
    if !applied
        .iter()
        .any(|existing| matches!(existing, GuardrailValue::Text(text) if text == guardrail_name))
    {
        applied.push(GuardrailValue::Text(guardrail_name.to_owned()));
    }
    bucket.insert(APPLIED_KEY.to_owned(), GuardrailValue::Array(applied));
    data.insert(key.to_owned(), GuardrailValue::Object(bucket));
}
