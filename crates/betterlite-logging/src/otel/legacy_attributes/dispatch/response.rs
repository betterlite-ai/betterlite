use crate::otel::legacy_attributes::error::LegacyAttributesError;
use crate::otel::model::metadata::wire::MetadataMap;
use crate::otel::model::utils::coercion::OtelModelValue;
use crate::spend_bodies::redaction::redact_response;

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
    let projected = redact_response(original);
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
