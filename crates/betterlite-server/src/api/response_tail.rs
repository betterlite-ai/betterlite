use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_db::compliance_redaction::{self, RedactionKeys};
use betterlite_guardrails::guardrail_metadata::is_pillar_header;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::guardrail_pricing::entries::{
    GuardrailInformation, guardrail_information_cost,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde_json::Number;

use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView, LoggingHeaderView};
use crate::pre_call::step_port::PreCallOutput;

pub(crate) mod google;
mod tests;

const HIDDEN_PARAMS: &str = "_hidden_params";
const GUARDRAIL_INFORMATION: &str = "standard_logging_guardrail_information";
const GUARDRAIL_RESPONSE: &str = "guardrail_information";
const GUARDRAIL_FIELDS: [&str; 8] = [
    "applied_guardrails",
    "guardrail_scan_ids",
    "guardrail_scan_metadata",
    "applied_policies",
    "policy_sources",
    "semantic-similarity",
    "_pillar_response_headers_trusted",
    "pillar_flagged",
];
const METADATA_BUCKETS: [&str; 2] = ["metadata", "litellm_metadata"];
// LiteLLM's _RESPONSE_REDACTED_KEYS
const REDACTED_KEYS: [&str; 4] = ["keyword", "snippet", "match", "regex"];

// These views implement Debug. Provider credentials can occur in either source.
pub fn logging_view(
    prepared: &PreCallOutput,
) -> Result<(LoggingHeaderView, JsonMap), ResponseRewriteError> {
    let PreCallOutput { data, logging } = prepared;
    let mut request = JsonMap::new();
    if let Some(JsonValue::String(id)) = data.get("litellm_call_id") {
        request.insert("litellm_call_id".to_owned(), JsonValue::String(id.clone()));
    }
    for bucket in METADATA_BUCKETS {
        if let Some(JsonValue::Object(fields)) = data.get(bucket) {
            request.insert(
                bucket.to_owned(),
                JsonValue::Object(header_metadata(bucket, fields)),
            );
        }
    }
    Ok((header_view(logging)?, request))
}

// the logging object's half of the view, for a route that holds the object apart from its data
pub fn header_view(logging: &LoggingState) -> Result<LoggingHeaderView, ResponseRewriteError> {
    let mut params = JsonMap::new();
    for bucket in METADATA_BUCKETS {
        let Some(Json::Object(fields)) = logging.litellm_params.get(bucket) else {
            continue;
        };
        let Some(Json::Text(name)) = fields.get("deployment") else {
            continue;
        };
        let mut metadata = JsonMap::new();
        metadata.insert("deployment".to_owned(), JsonValue::String(name.clone()));
        params.insert(bucket.to_owned(), JsonValue::Object(metadata));
    }
    Ok(LoggingHeaderView {
        cost_breakdown: logging.cost_breakdown.as_ref().map(transcode).transpose()?,
        call_type: logging.call_type.clone(),
        litellm_params: Some(params),
        response_timing_metrics: Some(transcode(&logging.response_timing_metrics)?),
    })
}

fn header_metadata(bucket: &str, fields: &JsonMap) -> JsonMap {
    let mut metadata = JsonMap::new();
    for key in GUARDRAIL_FIELDS {
        if let Some(value) = fields.get(key) {
            metadata.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(value) = fields.get("pillar_response_headers") {
        let projected = value.as_object().map_or(JsonValue::Null, |headers| {
            let pillar = headers
                .iter()
                .filter(|(name, _)| is_pillar_header(name))
                .map(|(name, entry)| (name.clone(), entry.clone()))
                .collect();
            JsonValue::Object(pillar)
        });
        metadata.insert("pillar_response_headers".to_owned(), projected);
    }
    if let Some(cost) = fields
        .get("routing_decision")
        .and_then(|decision| decision.get("classifier_cost"))
        .filter(|item| item.is_number())
    {
        let mut routing = JsonMap::new();
        routing.insert("classifier_cost".to_owned(), cost.clone());
        metadata.insert("routing_decision".to_owned(), JsonValue::Object(routing));
    }
    if bucket == "metadata" {
        remaining_limits(fields, &mut metadata);
        return metadata;
    }
    if let Some(id) = fields
        .get("model_info")
        .and_then(|info| info.get("id"))
        .and_then(JsonValue::as_str)
    {
        let mut info = JsonMap::new();
        info.insert("id".to_owned(), JsonValue::from(id));
        metadata.insert("model_info".to_owned(), JsonValue::Object(info));
    }
    metadata
}

fn remaining_limits(fields: &JsonMap, metadata: &mut JsonMap) {
    let group = fields.get("model_group").and_then(JsonValue::as_str);
    if let Some(name) = group {
        metadata.insert("model_group".to_owned(), JsonValue::from(name));
    }
    for kind in ["requests", "tokens"] {
        let key = format!("litellm-key-remaining-{kind}-{}", group.unwrap_or("None"));
        if let Some(value @ (JsonValue::Number(_) | JsonValue::String(_))) = fields.get(&key) {
            metadata.insert(key, value.clone());
        }
    }
}

// ProxyBaseLLMRequestProcessing.get_custom_headers as the success tail calls it, minus the logging object
#[must_use]
pub fn header_input(
    key: KeyHeaderView,
    call_id: Option<&str>,
    hidden: &JsonMap,
    data: &JsonMap,
    response_cost: Option<JsonValue>,
) -> CustomHeadersInput {
    let model_region = key.allowed_model_region.clone();
    CustomHeadersInput {
        key,
        call_id: call_id.map(str::to_owned),
        model_id: hidden
            .get("model_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
            .or_else(|| request_model_id(data).map(str::to_owned)),
        cache_key: hidden
            .get("cache_key")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        api_base: hidden
            .get("api_base")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        version: None,
        model_region,
        response_cost,
        hidden_params: hidden.clone(),
        fastest_batch: hidden
            .get("fastest_response_batch_completion")
            .and_then(JsonValue::as_bool),
        request_data: data.clone(),
        timeout: None,
        logging: None,
        read_timing_from_logging: true,
        extra: additional_headers(hidden),
    }
}

// The response cost the headers carry: the hidden cost, plus the guardrail cost when there is one
#[must_use]
pub fn header_cost(hidden: &JsonMap, data: &JsonMap) -> Option<JsonValue> {
    let recorded = hidden.get("response_cost");
    let guardrail = guardrail_cost(data);
    if guardrail <= Decimal::ZERO {
        return recorded.cloned();
    }
    let base = recorded.and_then(JsonValue::as_f64).unwrap_or(0.0_f64);
    // float_arithmetic is denied; base * 1.0 is exact, so the fused step computes base + guardrail
    let total = base.mul_add(1.0_f64, guardrail.to_f64()?);
    Number::from_f64(total).map(JsonValue::Number)
}

// attach_guardrail_information: the hidden map leaves, and the recorded guardrail entries come back redacted
pub fn finish_body(body: &mut JsonMap, data: &JsonMap) {
    body.remove(HIDDEN_PARAMS);
    if !guardrail_response_requested(data) {
        return;
    }
    let entries = recorded_guardrail_information(data)
        .into_iter()
        .filter_map(redacted_entry)
        .collect();
    body.insert(GUARDRAIL_RESPONSE.to_owned(), JsonValue::Array(entries));
}

fn request_model_id(data: &JsonMap) -> Option<&str> {
    data.get("litellm_metadata")?
        .get("model_info")?
        .get("id")?
        .as_str()
}

// getattr(response, "_hidden_params", {}).get("additional_headers", {})
fn additional_headers(hidden: &JsonMap) -> Vec<(String, JsonValue)> {
    let Some(JsonValue::Object(headers)) = hidden.get("additional_headers") else {
        return Vec::new();
    };
    headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

// get_or_create_metadata_bucket(self.data): litellm_metadata wins whenever the key is present, even when it is not a mapping
fn guardrail_cost(data: &JsonMap) -> Decimal {
    let name = if data.contains_key("litellm_metadata") {
        "litellm_metadata"
    } else {
        "metadata"
    };
    let Some(JsonValue::Object(metadata)) = data.get(name) else {
        return Decimal::ZERO;
    };
    let Some(raw) = metadata.get(GUARDRAIL_INFORMATION) else {
        return Decimal::ZERO;
    };
    let Ok(information) = serde_json::from_value::<GuardrailInformation>(raw.clone()) else {
        tracing::warn!("the recorded guardrail information is not readable");
        return Decimal::ZERO;
    };
    match guardrail_information_cost(&information) {
        Ok(cost) => cost,
        Err(error) => {
            tracing::warn!(%error, "the recorded guardrail cost cannot be priced");
            Decimal::ZERO
        }
    }
}

// _request_metadata_buckets: metadata first, then litellm_metadata
fn metadata_buckets(data: &JsonMap) -> impl Iterator<Item = &JsonMap> {
    ["metadata", "litellm_metadata"]
        .into_iter()
        .filter_map(|name| match data.get(name) {
            Some(JsonValue::Object(bucket)) => Some(bucket),
            Some(_) | None => None,
        })
}

fn guardrail_response_requested(data: &JsonMap) -> bool {
    metadata_buckets(data).any(|bucket| {
        matches!(
            bucket.get("include_guardrail_response"),
            Some(JsonValue::Bool(true))
        )
    })
}

fn recorded_guardrail_information(data: &JsonMap) -> Vec<JsonValue> {
    metadata_buckets(data)
        .find_map(|bucket| match bucket.get(GUARDRAIL_INFORMATION) {
            Some(JsonValue::Array(entries)) => Some(entries.clone()),
            Some(_) | None => None,
        })
        .unwrap_or_default()
}

fn redacted_entry(entry: JsonValue) -> Option<JsonValue> {
    let JsonValue::Object(fields) = entry else {
        return None;
    };
    let value = JsonValue::Object(fields);
    let Ok(parsed) = serde_json::from_value::<Json>(value.clone()) else {
        return Some(value);
    };
    let keys = RedactionKeys {
        names: REDACTED_KEYS.iter().map(|key| (*key).to_owned()).collect(),
    };
    // ast-grep-ignore: no-long-names - B3688 owns this shared walker under its 34-character name
    let redacted = compliance_redaction::redact_nested_match_and_regex_keys(&parsed, &keys);
    Some(serde_json::to_value(redacted).unwrap_or(value))
}
