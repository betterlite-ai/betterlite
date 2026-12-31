use betterlite_models::decisions::Json;

use crate::otel::legacy_attributes::error::LegacyAttributesError;
use crate::otel::model::metadata::wire::MetadataMap;
use crate::otel::model::utils::coercion::OtelModelValue;
use crate::spend_bodies::redaction::redact_response;
use crate::spend_bodies::support::Fields;

pub(super) fn private_response(
    kwargs: &MetadataMap,
    response: &OtelModelValue,
) -> Result<OtelModelValue, LegacyAttributesError> {
    if let Some(fields) = response.as_object()
        && let Some(data) = fields.get("data").and_then(OtelModelValue::as_array)
        && is_embedding(kwargs, data)
    {
        // Avoid cloning or serializing the vectors just to discard them.
        let mut embedding = MetadataMap::new();
        for key in ["model", "object", "usage"] {
            if let Some(value) = fields.get(key) {
                embedding.insert(key.to_owned(), value.clone());
            }
        }
        embedding.insert("data".to_owned(), OtelModelValue::Array(Vec::new()));
        return Ok(OtelModelValue::Object(embedding));
    }
    let original = serde_json::from_value(serde_json::to_value(response)?)?;
    let mut projected = redact_response(original);
    if let Json::Object(fields) = &mut projected {
        if fields.contains_key("output") {
            clear(fields, &["reasoning", "instructions"]);
            scrub_output(fields);
        }
        if let Some(Json::List(choices)) = fields.get_mut("choices") {
            for choice in choices {
                if let Json::Object(item) = choice {
                    scrub_choice(item);
                }
            }
        }
    }
    Ok(serde_json::from_value(serde_json::to_value(projected)?)?)
}

fn is_embedding(kwargs: &MetadataMap, data: &[OtelModelValue]) -> bool {
    let call_type = kwargs
        .get("standard_logging_object")
        .and_then(OtelModelValue::as_object)
        .and_then(|payload| payload.get("call_type"))
        .or_else(|| kwargs.get("call_type"))
        .and_then(OtelModelValue::as_str);
    matches!(call_type, Some("embedding" | "aembedding"))
        || data
            .first()
            .and_then(OtelModelValue::as_object)
            .is_some_and(|item| item.contains_key("embedding"))
}

// Weave serializes the whole response, including fields that can reconstruct the redacted text.
fn scrub_choice(choice: &mut Fields) {
    clear(choice, &["logprobs"]);
    for key in ["message", "delta"] {
        let Some(Json::Object(message)) = choice.get_mut(key) else {
            continue;
        };
        clear(message, &["reasoning_items", "images", "refusal"]);
        if let Some(Json::List(calls)) = message.get_mut("tool_calls") {
            scrub_custom_inputs(calls);
        }
    }
}

fn scrub_custom_inputs(calls: &mut [Json]) {
    for call in calls {
        if let Json::Object(fields) = call
            && let Some(Json::Object(custom)) = fields.get_mut("custom")
        {
            clear(custom, &["input"]);
        }
    }
}

fn scrub_output(response: &mut Fields) {
    let Some(Json::List(items)) = response.get_mut("output") else {
        return;
    };
    for item in items {
        let Json::Object(fields) = item else {
            continue;
        };
        if let Some(Json::List(content)) = fields.get_mut("content") {
            for part in content {
                if let Json::Object(entry) = part {
                    clear(entry, &["logprobs"]);
                }
            }
        }
    }
}

fn clear(fields: &mut Fields, keys: &[&str]) {
    for key in keys {
        if let Some(value) = fields.get_mut(*key) {
            *value = Json::Null;
        }
    }
}
