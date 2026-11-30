use std::sync::Mutex;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::Number;

use super::lock;
use crate::router_completion::ports::FallbackStreamHelpers;
use crate::router_completion::types::{PreparedHidden, RouterError};

// B311's fallback stream helpers over the JSON chunks a sync stream carries; the calls are recorded for the tests.
pub(crate) struct FakeHelpers {
    pub(crate) calls: Mutex<Vec<String>>,
}

impl FakeHelpers {
    fn record(&self, call: &str) {
        lock(&self.calls).push(call.to_owned());
    }
}

impl FallbackStreamHelpers for FakeHelpers {
    fn partial_usage(&self, chunks: &[Json]) -> Option<JsonObject> {
        self.record("partial_usage");
        let mut prompt_tokens: Option<u64> = None;
        let mut completion_tokens: Option<u64> = None;
        let mut prompt_details: Option<JsonObject> = None;
        let mut completion_details: Option<JsonObject> = None;
        for usage in chunks.iter().filter_map(usage_object) {
            prompt_tokens =
                keep_reported(prompt_tokens, count(usage, "prompt_tokens").unwrap_or(0));
            completion_tokens = keep_reported(
                completion_tokens,
                count(usage, "completion_tokens").unwrap_or(0),
            );
            prompt_details = details(usage, "prompt_tokens_details").or(prompt_details);
            completion_details = details(usage, "completion_tokens_details").or(completion_details);
        }
        let prompt = prompt_tokens?;
        let completion = completion_tokens?;
        let mut reported = JsonObject::new();
        reported.insert(String::from("prompt_tokens"), number(prompt));
        reported.insert(String::from("completion_tokens"), number(completion));
        reported.insert(
            String::from("total_tokens"),
            number(prompt.checked_add(completion)?),
        );
        if let Some(found) = prompt_details {
            reported.insert(String::from("prompt_tokens_details"), Json::Object(found));
        }
        if let Some(found) = completion_details {
            reported.insert(
                String::from("completion_tokens_details"),
                Json::Object(found),
            );
        }
        Some(reported)
    }

    fn combine_usage(
        &self,
        fallback: &JsonObject,
        partial: &JsonObject,
    ) -> Result<JsonObject, RouterError> {
        self.record("combine_usage");
        let mut combined = fallback.clone();
        for field in ["prompt_tokens", "completion_tokens", "total_tokens"] {
            let current = count_value(combined.get(field));
            let total = usage_sum(current, count_value(partial.get(field)), field)?;
            combined.insert(String::from(field), number(total));
        }
        for field in ["prompt_tokens_details", "completion_tokens_details"] {
            let Some(Json::Object(reported)) = partial.get(field) else {
                continue;
            };
            let mut merged = details(&combined, field).unwrap_or_default();
            for (name, value) in reported {
                let current = count_value(merged.get(name));
                let total = usage_sum(current, count_value(Some(value)), name)?;
                merged.insert(name.clone(), number(total));
            }
            combined.insert(String::from(field), Json::Object(merged));
        }
        Ok(combined)
    }

    fn has_generated_content(&self, chunks: &[Json]) -> bool {
        self.record("has_generated_content");
        chunks.iter().any(|chunk| {
            let Json::Object(fields) = chunk else {
                return false;
            };
            let Some(Json::List(choices)) = fields.get("choices") else {
                return false;
            };
            choices.first().is_some_and(delta_has_generated_content)
        })
    }

    fn prepare_hidden(&self, hidden: JsonObject) -> PreparedHidden {
        self.record("prepare_hidden");
        let headers = header_map(hidden.get("additional_headers"));
        PreparedHidden { hidden, headers }
    }

    fn adopted_hidden(&self, prepared: &PreparedHidden) -> Option<(JsonObject, JsonObject)> {
        self.record("adopted_hidden");
        if prepared.hidden.is_empty() {
            return None;
        }
        let mut hidden = prepared.hidden.clone();
        hidden.insert(
            String::from("additional_headers"),
            Json::Object(prepared.headers.clone()),
        );
        let mut base_hidden = hidden.clone();
        base_hidden.insert(String::from("response_cost"), Json::Null);
        Some((hidden, base_hidden))
    }

    fn apply_to_item(&self, item: &mut Json, prepared: &PreparedHidden) {
        self.record("apply_to_item");
        let Json::Object(fields) = item else {
            return;
        };
        let Some(Json::Object(own)) = fields.get("_hidden_params").cloned() else {
            return;
        };
        let mut merged = own;
        let mut headers = header_map(merged.get("additional_headers"));
        for (name, value) in &prepared.hidden {
            merged.insert(name.clone(), value.clone());
        }
        for (name, value) in &prepared.headers {
            headers.insert(name.clone(), value.clone());
        }
        merged.insert(String::from("additional_headers"), Json::Object(headers));
        fields.insert(String::from("_hidden_params"), Json::Object(merged));
    }
}

// The delta members B311's Delta models; audio, images, annotations and reasoning_items stay out (B311.yaml).
fn delta_has_generated_content(choice: &Json) -> bool {
    let Json::Object(fields) = choice else {
        return false;
    };
    let Some(Json::Object(delta)) = fields.get("delta") else {
        return false;
    };
    let output = [
        "content",
        "tool_calls",
        "function_call",
        "reasoning_content",
        "thinking_blocks",
    ];
    output.into_iter().any(|name| value_is_set(delta.get(name)))
}

fn value_is_set(value: Option<&Json>) -> bool {
    match value {
        Some(Json::Text(text)) => !text.is_empty(),
        Some(Json::List(items)) => !items.is_empty(),
        Some(Json::Object(fields)) => !fields.is_empty(),
        Some(_) | None => false,
    }
}

fn usage_object(chunk: &Json) -> Option<&JsonObject> {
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

fn keep_reported(current: Option<u64>, reported: u64) -> Option<u64> {
    if current.is_some_and(|existing| existing > 0) {
        return current;
    }
    Some(reported)
}

fn usage_sum(fallback: u64, partial: u64, field: &str) -> Result<u64, RouterError> {
    fallback
        .checked_add(partial)
        .ok_or_else(|| RouterError::from(format!("usage counter overflow for {field}")))
}

fn header_map(value: Option<&Json>) -> JsonObject {
    if let Some(Json::Object(headers)) = value {
        return headers.clone();
    }
    JsonObject::new()
}

fn number(value: u64) -> Json {
    Json::Number(Number::from(value))
}
