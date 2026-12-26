use betterlite_config::sections::settings::JsonValue;
use betterlite_models::params::classification::CHAT_STANDARD_PARAMETER_NAMES;
use betterlite_models::prompt_contracts::PromptParams;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Object;
use serde_path_to_error::Segment;

use super::ExecutionError;
use crate::routes::chat::provider_fields::{REFUSED_KEYS, provider_fields};

pub(super) fn provider_request(
    original: &PromptParams,
    data: &Object,
) -> Result<ChatRequest, ExecutionError> {
    check_options(data)?;
    let fields = provider_fields(data, [], |key| {
        original.contains_key(key)
            || CHAT_STANDARD_PARAMETER_NAMES.contains(&key)
            || matches!(key, "model" | "messages")
    });
    let request: ChatRequest = serde_path_to_error::deserialize(JsonValue::Object(fields))
        .map_err(|error| {
            let name = if let Some(Segment::Map { key }) = error.path().iter().next() {
                key.clone()
            } else {
                "messages".to_owned()
            };
            ExecutionError::Request {
                name,
                source: error.into_inner(),
            }
        })?;
    check_headers(&request)?;
    Ok(request)
}

fn check_options(fields: &Object) -> Result<(), ExecutionError> {
    for name in REFUSED_KEYS {
        if fields.get(name).is_some_and(|value| !value.is_null()) {
            return Err(ExecutionError::Parameter { name });
        }
    }
    if !matches!(
        fields.get("api_version"),
        None | Some(JsonValue::Null | JsonValue::String(_))
    ) {
        return Err(ExecutionError::Parameter {
            name: "api_version",
        });
    }
    if !matches!(
        fields.get("enable_tag_filtering"),
        None | Some(JsonValue::Null | JsonValue::Bool(_))
    ) {
        return Err(ExecutionError::Parameter {
            name: "enable_tag_filtering",
        });
    }
    Ok(())
}

fn check_headers(request: &ChatRequest) -> Result<(), ExecutionError> {
    request
        .extra_headers()
        .map_err(|source| ExecutionError::Request {
            name: "extra_headers".to_owned(),
            source,
        })?;
    request
        .supplied_header_entries()
        .map_err(|source| ExecutionError::Request {
            name: "headers".to_owned(),
            source,
        })?;
    Ok(())
}
