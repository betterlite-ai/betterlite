use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::Number;

use super::types::RouterError;

// stream_chunk_builder(chunks).usage over the usage the failed stream reported, without the tokenizer estimate.
pub(crate) fn partial_usage(chunks: &[Json]) -> Option<JsonObject> {
    let mut prompt_tokens: Option<u64> = None;
    let mut completion_tokens: Option<u64> = None;
    let mut prompt_details: Option<JsonObject> = None;
    let mut completion_details: Option<JsonObject> = None;
    for usage in chunks.iter().filter_map(usage_object) {
        prompt_tokens = keep_reported(prompt_tokens, count(usage, "prompt_tokens").unwrap_or(0));
        completion_tokens = keep_reported(
            completion_tokens,
            count(usage, "completion_tokens").unwrap_or(0),
        );
        prompt_details = details(usage, "prompt_tokens_details").or(prompt_details);
        completion_details = details(usage, "completion_tokens_details").or(completion_details);
    }
    reported_usage(
        prompt_tokens?,
        completion_tokens?,
        prompt_details,
        completion_details,
    )
}

// The object stream_chunk_builder reports: the three counts and whatever details the stream reported.
fn reported_usage(
    prompt_tokens: u64,
    completion_tokens: u64,
    prompt_details: Option<JsonObject>,
    completion_details: Option<JsonObject>,
) -> Option<JsonObject> {
    let total = prompt_tokens.checked_add(completion_tokens)?;
    let mut combined = JsonObject::new();
    combined.insert(
        String::from("prompt_tokens"),
        Json::Number(Number::from(prompt_tokens)),
    );
    combined.insert(
        String::from("completion_tokens"),
        Json::Number(Number::from(completion_tokens)),
    );
    combined.insert(
        String::from("total_tokens"),
        Json::Number(Number::from(total)),
    );
    if let Some(details) = prompt_details {
        combined.insert(String::from("prompt_tokens_details"), Json::Object(details));
    }
    if let Some(details) = completion_details {
        combined.insert(
            String::from("completion_tokens_details"),
            Json::Object(details),
        );
    }
    Some(combined)
}

// A reported count is never replaced by a later zero, and a first zero is still the count that was reported.
fn keep_reported(current: Option<u64>, reported: u64) -> Option<u64> {
    if current.is_some_and(|existing| existing > 0) {
        return current;
    }
    Some(reported)
}

// BaseTokenUsageProcessor.combine_usage_objects over the fallback usage and the failed stream's partial usage.
pub(crate) fn combine(
    fallback: &JsonObject,
    partial: &JsonObject,
) -> Result<JsonObject, RouterError> {
    let mut combined = fallback.clone();
    for field in ["prompt_tokens", "completion_tokens", "total_tokens"] {
        let current = count_value(combined.get(field));
        let total = sum(current, count_value(partial.get(field)), field)?;
        combined.insert(String::from(field), Json::Number(Number::from(total)));
    }
    for field in ["prompt_tokens_details", "completion_tokens_details"] {
        let Some(Json::Object(reported)) = partial.get(field) else {
            continue;
        };
        let mut merged = details(&combined, field).unwrap_or_default();
        for (name, value) in reported {
            let current = count_value(merged.get(name));
            let total = sum(current, count_value(Some(value)), name)?;
            merged.insert(name.clone(), Json::Number(Number::from(total)));
        }
        combined.insert(String::from(field), Json::Object(merged));
    }
    Ok(combined)
}

fn sum(fallback: u64, partial: u64, field: &str) -> Result<u64, RouterError> {
    fallback
        .checked_add(partial)
        .ok_or_else(|| RouterError::from(format!("usage counter overflow for {field}")))
}

pub(crate) fn usage_object(chunk: &Json) -> Option<&JsonObject> {
    let Json::Object(fields) = chunk else {
        return None;
    };
    if let Some(Json::Object(usage)) = fields.get("usage") {
        return Some(usage);
    }
    None
}

fn count(fields: &JsonObject, name: &str) -> Option<u64> {
    match fields.get(name) {
        Some(Json::Number(number)) => number.as_u64(),
        Some(_) | None => None,
    }
}

fn count_value(value: Option<&Json>) -> u64 {
    if let Some(Json::Number(number)) = value {
        return number.as_u64().unwrap_or(0);
    }
    0
}

fn details(fields: &JsonObject, name: &str) -> Option<JsonObject> {
    if let Some(Json::Object(details)) = fields.get(name) {
        return Some(details.clone());
    }
    None
}
