use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::guardrails::hook_execution::bridge::{metadata_buckets, write_buckets};
use crate::guardrails::hook_execution::execute::HookExecution;

const METADATA: &str = "metadata";
const LITELLM_METADATA: &str = "litellm_metadata";
const GUARDRAILS: &str = "guardrails";
const APPLIED_GUARDRAILS: &str = "applied_guardrails";

// LiteLLM's ProxyLogging._process_guardrail_metadata
pub fn process_guardrail_metadata(execution: &HookExecution, data: &mut JsonMap) {
    let standard = data.get(METADATA).and_then(JsonValue::as_object);
    let litellm = data.get(LITELLM_METADATA).and_then(JsonValue::as_object);
    let applied = selected_field(standard, litellm, APPLIED_GUARDRAILS);
    let Some(JsonValue::Array(configured)) = selected_field(standard, litellm, GUARDRAILS) else {
        return;
    };
    if configured.is_empty() {
        return;
    }
    let done: &[JsonValue] = match applied {
        Some(JsonValue::Array(names)) => names,
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Object(_),
        )
        | None => &[],
    };
    let names = pending_names(configured, done);
    if names.is_empty() {
        return;
    }
    record_applied(execution, data, &names);
}

// metadata.guardrails decides when it holds the key, else litellm_metadata.guardrails does
fn selected_field<'meta>(
    standard: Option<&'meta JsonMap>,
    litellm: Option<&'meta JsonMap>,
    key: &str,
) -> Option<&'meta JsonValue> {
    if let Some(metadata) = standard
        && let Some(value) = metadata.get(key)
    {
        return Some(value);
    }
    litellm.and_then(|metadata| metadata.get(key))
}

// a name already listed in the bucket metadata opened is not added again through the recorder
fn pending_names(configured: &[JsonValue], applied: &[JsonValue]) -> Vec<String> {
    configured
        .iter()
        .filter_map(JsonValue::as_str)
        .filter(|name| !applied.iter().any(|done| done.as_str() == Some(*name)))
        .map(str::to_owned)
        .collect()
}

fn record_applied(execution: &HookExecution, data: &mut JsonMap, names: &[String]) {
    let recorded = metadata_buckets(data).and_then(|mut buckets| {
        for name in names {
            execution.recorder.record(&mut buckets, Some(name.as_str()));
        }
        write_buckets(data, &buckets)
    });
    if let Err(error) = recorded {
        tracing::warn!("the guardrails from metadata were not recorded as applied: {error}");
    }
}
