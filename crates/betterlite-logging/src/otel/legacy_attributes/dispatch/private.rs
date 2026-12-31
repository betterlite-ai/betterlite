use crate::otel::model::metadata::wire::MetadataMap;
use crate::otel::model::utils::coercion::OtelModelValue;

const RESPONSE_ITEMS: [(&str, &[&str]); 2] = [
    ("choices", &["index", "finish_reason"]),
    ("output", &["type", "id", "status"]),
];

const TOKEN_COUNTS: &[&str] = &[
    "prompt_tokens",
    "completion_tokens",
    "input_tokens",
    "output_tokens",
    "total_tokens",
];

const USAGE_DETAILS: &[&str] = &[
    "cached_tokens",
    "cache_write_tokens",
    "cache_creation_tokens",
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

const METADATA_KEYS: &[&str] = &[
    "id",
    "request_id",
    "trace_id",
    "session_id",
    "litellm_call_id",
    "user_id",
    "team_id",
    "user_api_key_hash",
    "user_api_key_org_id",
    "user_api_key_project_id",
    "user_api_key_team_id",
    "user_api_key_user_id",
    "user_api_key_end_user_id",
    "model_id",
    "model_group",
    "deployment",
    "deployment_id",
    "api_base",
    "startTime",
    "endTime",
    "completionStartTime",
    "response_time",
    "litellm_overhead_time_ms",
    "cache_hit",
    "status",
];

pub(super) fn request(kwargs: &MetadataMap) -> MetadataMap {
    let mut request = scalars(kwargs, &["model"]);
    if let Some(provider) = kwargs
        .get("litellm_params")
        .and_then(OtelModelValue::as_object)
    {
        request.insert(
            "litellm_params".to_owned(),
            OtelModelValue::Object(scalars(provider, &["custom_llm_provider"])),
        );
    }
    // The lifecycle logger also passes model parameters to the writers as optional_params.
    model_parameters(kwargs, "optional_params", &mut request);
    metadata(kwargs, &mut request);
    if let Some(payload) = kwargs
        .get("standard_logging_object")
        .and_then(OtelModelValue::as_object)
    {
        let mut projected = scalars(payload, &["call_type", "trace_id", "response_cost"]);
        model_parameters(payload, "model_parameters", &mut projected);
        metadata(payload, &mut projected);
        request.insert(
            "standard_logging_object".to_owned(),
            OtelModelValue::Object(projected),
        );
    }
    request
}

fn model_parameters(source: &MetadataMap, name: &str, target: &mut MetadataMap) {
    let Some(params) = source.get(name).and_then(OtelModelValue::as_object) else {
        return;
    };
    let mut projected = MetadataMap::new();
    for (key, value) in params {
        let safe = match (key.as_str(), value) {
            (_, OtelModelValue::Null(()) | OtelModelValue::Bool(_) | OtelModelValue::Number(_))
            | ("tool_choice" | "reasoning_effort" | "service_tier", OtelModelValue::String(_)) => {
                value.clone()
            }
            ("response_format", OtelModelValue::Object(format)) => {
                let Some(kind @ OtelModelValue::String(_)) = format.get("type") else {
                    continue;
                };
                OtelModelValue::Object(MetadataMap::from([("type".to_owned(), kind.clone())]))
            }
            (
                _,
                OtelModelValue::String(_) | OtelModelValue::Array(_) | OtelModelValue::Object(_),
            ) => continue,
        };
        projected.insert(key.clone(), safe);
    }
    target.insert(name.to_owned(), OtelModelValue::Object(projected));
}

fn metadata(source: &MetadataMap, target: &mut MetadataMap) {
    if let Some(fields) = source.get("metadata").and_then(OtelModelValue::as_object) {
        let mut projected = scalars(fields, METADATA_KEYS);
        projected.extend(scalars(fields, TOKEN_COUNTS));
        target.insert("metadata".to_owned(), OtelModelValue::Object(projected));
    }
}

pub(super) fn response(value: &OtelModelValue) -> Option<OtelModelValue> {
    let fields = value.as_object()?;
    let mut projected = scalars(
        fields,
        &["id", "object", "created", "model", "system_fingerprint"],
    );
    if let Some(usage) = fields.get("usage").and_then(usage_counts) {
        projected.insert("usage".to_owned(), usage);
    }
    for (name, keys) in RESPONSE_ITEMS {
        if let Some(items) = fields.get(name).and_then(OtelModelValue::as_array) {
            let entries = items
                .iter()
                .filter_map(OtelModelValue::as_object)
                .map(|item| OtelModelValue::Object(scalars(item, keys)))
                .collect();
            projected.insert(name.to_owned(), OtelModelValue::Array(entries));
        }
    }
    Some(OtelModelValue::Object(projected))
}

fn scalars(fields: &MetadataMap, keys: &[&str]) -> MetadataMap {
    let mut projected = MetadataMap::new();
    for &key in keys {
        if let Some(value) = fields.get(key)
            && matches!(
                value,
                OtelModelValue::Null(())
                    | OtelModelValue::Bool(_)
                    | OtelModelValue::Number(_)
                    | OtelModelValue::String(_)
            )
        {
            projected.insert(key.to_owned(), value.clone());
        }
    }
    projected
}

fn usage_counts(value: &OtelModelValue) -> Option<OtelModelValue> {
    if matches!(value, OtelModelValue::Null(())) {
        return Some(OtelModelValue::Null(()));
    }
    let usage = value.as_object()?;
    let mut counts = scalars(usage, TOKEN_COUNTS);
    counts.extend(scalars(
        usage,
        &[
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "cost",
        ],
    ));
    for key in [
        "prompt_tokens_details",
        "completion_tokens_details",
        "input_tokens_details",
        "output_tokens_details",
        "server_tool_use",
    ] {
        let Some(details) = usage.get(key) else {
            continue;
        };
        let tokens = match details {
            OtelModelValue::Null(()) => OtelModelValue::Null(()),
            OtelModelValue::Object(fields) => {
                OtelModelValue::Object(scalars(fields, USAGE_DETAILS))
            }
            OtelModelValue::String(_)
            | OtelModelValue::Bool(_)
            | OtelModelValue::Number(_)
            | OtelModelValue::Array(_) => continue,
        };
        counts.insert(key.to_owned(), tokens);
    }
    Some(OtelModelValue::Object(counts))
}
