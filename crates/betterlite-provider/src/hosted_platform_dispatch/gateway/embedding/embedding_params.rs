use betterlite_models::params::ParameterError;
use betterlite_prompts::arguments::json::{Json, Object};

use crate::operation::OperationError;

// EmbeddingRequest's own fields; everything else is a provider field the client put in extra_body.
const STANDARD: [&str; 3] = ["dimensions", "encoding_format", "user"];
// the proxy pops both mock controls before litellm.embedding reads them
const MOCK_CONTROL_PARAMS: [&str; 2] = ["mock_response", "mock_tool_calls"];
const ROUTING: [&str; 2] = ["model", "input"];

// The request fields OpenAIEmbeddingConfig names; a field the caller left null is not a value it passed.
pub(super) fn standard_params(requested: &Object) -> Object {
    requested
        .iter()
        .filter(|(name, value)| STANDARD.contains(&name.as_str()) && *value != &Json::Null)
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

// add_provider_specific_params_to_optional_params: the client extra_body first, then every field outside the defaults.
pub(super) fn extra_fields(requested: &Object) -> Result<Object, OperationError> {
    let mut extra = Object::new();
    match requested.get("extra_body") {
        None | Some(Json::Null) => {}
        Some(Json::Object(client)) => {
            for (name, value) in client {
                if name != "model" {
                    extra.insert(name.clone(), value.clone());
                }
            }
        }
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(OperationError::Parameters {
                source: ParameterError::NotAnObject {
                    name: String::from("extra_body"),
                },
            });
        }
    }
    for (name, value) in requested {
        if name == "extra_body"
            || MOCK_CONTROL_PARAMS.contains(&name.as_str())
            || ROUTING.contains(&name.as_str())
            || STANDARD.contains(&name.as_str())
            || *value == Json::Null
        {
            continue;
        }
        extra.insert(name.clone(), value.clone());
    }
    Ok(extra)
}

pub(super) fn merge_provider_fields(
    optional: &mut Object,
    extra: Object,
) -> Result<(), OperationError> {
    if extra.is_empty() {
        return Ok(());
    }
    let mut body = match optional.shift_remove("extra_body") {
        None => Object::new(),
        Some(Json::Object(existing)) => existing,
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(OperationError::Parameters {
                source: ParameterError::NotAnObject {
                    name: String::from("extra_body"),
                },
            });
        }
    };
    body.extend(extra);
    optional.insert(String::from("extra_body"), Json::Object(body));
    Ok(())
}

// encoding_format comes from the argument, the mapped parameter, then LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT; "none" drops it.
pub(super) fn resolve_format(optional: &mut Object, configured: Option<&str>) {
    let explicit = optional
        .get("encoding_format")
        .and_then(|value| match value {
            Json::Text(text) => Some(text.clone()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        });
    let format = explicit.or_else(|| configured.map(str::to_owned));
    match format.filter(|candidate| candidate.trim().to_lowercase() != "none") {
        Some(selected) => {
            optional.insert(String::from("encoding_format"), Json::Text(selected));
        }
        None => {
            optional.shift_remove("encoding_format");
        }
    }
}
