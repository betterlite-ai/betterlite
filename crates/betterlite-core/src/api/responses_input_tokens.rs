pub mod error;
mod tests;

use betterlite_config::sections::settings::JsonValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde::de::DeserializeOwned;
use serde_json::from_value;

use crate::api::api_boundaries::ApiLimits;
use crate::api::request_body::JsonObject as RequestBody;
use crate::api::responses_input_messages::{InputRequest, input_messages};

use self::error::InputTokensError;

// the three fields LiteLLM builds into its TokenCountRequest payload for a Responses input
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputTokensCall {
    pub model: String,
    pub messages: Vec<JsonObject>,
    pub tools: Option<Vec<JsonObject>>,
}

// responses_input_tokens' body up to the token counter: the model and input guards, then B909's messages and the tools
pub fn project(
    body: &RequestBody,
    limits: ApiLimits,
    cache: &DualLocalCache,
) -> Result<InputTokensCall, InputTokensError> {
    let model = match body.get("model") {
        Some(JsonValue::String(model)) if !model.is_empty() => model.clone(),
        Some(_) | None => return Err(InputTokensError::MissingModel),
    };
    let Some(input) = body.get("input").filter(|value| !value.is_null()) else {
        return Err(InputTokensError::MissingInput);
    };
    if input.as_str().is_some_and(str::is_empty) || input.as_array().is_some_and(Vec::is_empty) {
        return Err(InputTokensError::EmptyInput);
    }
    let request = InputRequest {
        input: count_input(input)?,
        instructions: optional_field(body.get("instructions"), "instructions")?,
    };
    let messages = input_messages(&request, false, limits, cache)
        .map_err(InputTokensError::InputConversion)?
        .into_iter()
        .map(|message| {
            from_value::<JsonObject>(message).map_err(|source| InputTokensError::FieldConversion {
                field: "messages",
                source,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(InputTokensCall {
        model,
        messages,
        tools: optional_field(body.get("tools"), "tools")?,
    })
}

// LiteLLM forwards only a string or a list to the message builder; a bool, number or object contributes nothing
fn count_input(input: &JsonValue) -> Result<Option<Json>, InputTokensError> {
    match input {
        JsonValue::String(_) | JsonValue::Array(_) => {
            from_value(input.clone()).map(Some).map_err(|source| {
                InputTokensError::FieldConversion {
                    field: "input",
                    source,
                }
            })
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Object(_) => {
            Ok(None)
        }
    }
}

// LiteLLM forwards a field as sent: absent or null is None, and a present value is read into the field's type
fn optional_field<T>(
    setting: Option<&JsonValue>,
    field: &'static str,
) -> Result<Option<T>, InputTokensError>
where
    T: DeserializeOwned,
{
    match setting {
        None | Some(JsonValue::Null) => Ok(None),
        Some(value) => from_value(value.clone())
            .map_err(|source| InputTokensError::FieldConversion { field, source }),
    }
}
