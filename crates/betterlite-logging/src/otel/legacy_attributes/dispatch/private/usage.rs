use crate::otel::model::metadata::wire::MetadataMap;
use crate::otel::model::utils::coercion::OtelModelValue;

use super::TOKEN_COUNTS;

const USAGE_DETAILS: &[&str] = &[
    "cached_tokens",
    "cache_write_tokens",
    "cache_creation_tokens",
    "cache_creation_input_tokens",
    "google_maps_grounding_requests",
    "tool_use_tokens",
    "character_count",
    "image_count",
    "video_length_seconds",
    "audio_length_seconds",
    "query_count",
    "audio_tokens",
    "reasoning_tokens",
    "text_tokens",
    "image_tokens",
    "video_tokens",
    "accepted_prediction_tokens",
    "rejected_prediction_tokens",
    "web_search_requests",
    "tool_search_requests",
    "browser_open_requests",
];

const CACHE_DETAILS: [(&str, &[&str]); 2] = [
    (
        "cache_creation_token_details",
        &["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"],
    ),
    (
        "cached_tokens_details",
        &["text_tokens", "audio_tokens", "image_tokens"],
    ),
];

pub(super) fn counts(value: &OtelModelValue) -> Option<OtelModelValue> {
    if matches!(value, OtelModelValue::Null(())) {
        return Some(OtelModelValue::Null(()));
    }
    let usage = value.as_object()?;
    let mut projected = counters(usage, TOKEN_COUNTS);
    projected.extend(counters(
        usage,
        &[
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "cost",
            "seconds",
        ],
    ));
    for key in [
        "prompt_tokens_details",
        "completion_tokens_details",
        "input_tokens_details",
        "output_tokens_details",
        "input_token_details",
        "output_token_details",
        "server_tool_use",
    ] {
        if let Some(details) = usage.get(key).and_then(detail_counts) {
            projected.insert(key.to_owned(), details);
        }
    }
    Some(OtelModelValue::Object(projected))
}

fn detail_counts(value: &OtelModelValue) -> Option<OtelModelValue> {
    if matches!(value, OtelModelValue::Null(())) {
        return Some(OtelModelValue::Null(()));
    }
    let fields = value.as_object()?;
    let mut details = counters(fields, USAGE_DETAILS);
    for (name, keys) in CACHE_DETAILS {
        let Some(cache) = fields.get(name) else {
            continue;
        };
        match cache {
            OtelModelValue::Object(breakdown) => {
                details.insert(
                    name.to_owned(),
                    OtelModelValue::Object(counters(breakdown, keys)),
                );
            }
            OtelModelValue::Null(()) => {
                details.insert(name.to_owned(), OtelModelValue::Null(()));
            }
            OtelModelValue::Bool(_)
            | OtelModelValue::Number(_)
            | OtelModelValue::String(_)
            | OtelModelValue::Array(_) => {}
        }
    }
    Some(OtelModelValue::Object(details))
}

fn counters(fields: &MetadataMap, keys: &[&str]) -> MetadataMap {
    keys.iter()
        .filter_map(|&key| {
            let count = fields.get(key).filter(|value| {
                matches!(value, OtelModelValue::Number(_) | OtelModelValue::Null(()))
            })?;
            Some((key.to_owned(), count.clone()))
        })
        .collect()
}
