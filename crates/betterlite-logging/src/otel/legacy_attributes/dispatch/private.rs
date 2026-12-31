use opentelemetry::trace::Span;

use super::last_wins::LastWins;
use crate::otel::integrations::arize_attributes::{keys, truthy::is_truthy};
use crate::otel::model::metadata::wire::MetadataMap;
use crate::otel::model::utils::coercion::OtelModelValue;
use crate::otel::span_attributes::SafeSetAttribute as _;

mod usage;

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
        if key == "user" {
            continue;
        }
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

// The shared writer sees only projected fields. Resolve identity from the original
// request without putting user or tool data back into its serialized parameters.
pub(super) fn identifiers<S>(span: &mut LastWins<'_, S>, kwargs: &MetadataMap)
where
    S: Span,
{
    let Some(payload) = kwargs
        .get("standard_logging_object")
        .and_then(OtelModelValue::as_object)
    else {
        return;
    };
    let has_user = [
        kwargs.get("optional_params"),
        payload.get("model_parameters"),
    ]
    .into_iter()
    .flatten()
    .filter_map(OtelModelValue::as_object)
    .filter_map(|params| params.get("user"))
    .any(is_truthy);
    if has_user {
        // A hidden request user still takes precedence over the API key owner.
        span.attributes
            .retain(|pair| pair.key.as_str() != keys::USER_ID);
    }
    if payload.get("call_type").and_then(OtelModelValue::as_str) == Some("call_mcp_tool")
        && let Some(tool) = payload
            .get("metadata")
            .and_then(OtelModelValue::as_object)
            .and_then(|fields| fields.get("mcp_tool_call_metadata"))
            .and_then(OtelModelValue::as_object)
        && let Some(name) = ["name", "namespaced_tool_name"]
            .into_iter()
            .filter_map(|key| tool.get(key))
            .find(|value| value.as_str().is_some_and(|text| !text.is_empty()))
    {
        span.safe_set_attribute(keys::TOOL_NAME, name);
    }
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
    if let Some(usage) = fields.get("usage").and_then(usage::counts) {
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
