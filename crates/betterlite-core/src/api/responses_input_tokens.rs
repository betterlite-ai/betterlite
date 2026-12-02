use betterlite_config::sections::settings::JsonValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::from_value;
use thiserror::Error;

use crate::api::api_boundaries::ApiLimits;
use crate::api::request_body::JsonObject as RequestBody;
use crate::api::responses_input_messages::{InputRequest, input_messages};

mod tests;

// LiteLLM's four rejections for a token count: two missing params, the empty str/list, and every conversion failure
#[derive(Debug, Error, PartialEq, Eq)]
pub enum InputTokensError {
    #[error("Missing required parameter: 'model'.")]
    MissingModel,
    #[error("Missing required parameter: 'input'.")]
    MissingInput,
    #[error(
        "One of \"input\" or \"previous_response_id\" or 'prompt' or 'conversation' must be provided."
    )]
    EmptyInput,
    #[error("Invalid request for token counting: {message}")]
    Conversion { message: String },
}

impl InputTokensError {
    // the 400 envelope's param: LiteLLM names the missing parameter and leaves it null on a conversion failure
    #[must_use]
    pub const fn param(&self) -> Option<&'static str> {
        match self {
            Self::MissingModel => Some("model"),
            Self::MissingInput => Some("input"),
            Self::EmptyInput | Self::Conversion { .. } => None,
        }
    }

    // the 400 envelope's code: missing_required_parameter for the three guards, null for a conversion failure
    #[must_use]
    pub const fn code(&self) -> Option<&'static str> {
        match self {
            Self::MissingModel | Self::MissingInput | Self::EmptyInput => {
                Some("missing_required_parameter")
            }
            Self::Conversion { .. } => None,
        }
    }
}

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
        instructions: instructions(body.get("instructions"))?,
    };
    let messages = input_messages(&request, false, limits, cache)
        .map_err(|error| InputTokensError::Conversion {
            message: error.to_string(),
        })?
        .into_iter()
        .map(|message| {
            from_value::<JsonObject>(message).map_err(|error| InputTokensError::Conversion {
                message: error.to_string(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(InputTokensCall {
        model,
        messages,
        tools: tools(body.get("tools"))?,
    })
}

// LiteLLM forwards only a string or a list to the message builder; a bool, number or object contributes nothing
fn count_input(input: &JsonValue) -> Result<Option<Json>, InputTokensError> {
    match input {
        JsonValue::String(_) | JsonValue::Array(_) => {
            from_value(input.clone())
                .map(Some)
                .map_err(|error| InputTokensError::Conversion {
                    message: error.to_string(),
                })
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Object(_) => {
            Ok(None)
        }
    }
}

fn instructions(setting: Option<&JsonValue>) -> Result<Option<String>, InputTokensError> {
    match setting {
        None | Some(JsonValue::Null) => Ok(None),
        Some(value) => from_value(value.clone()).map_err(|error| InputTokensError::Conversion {
            message: format!("instructions: {error}"),
        }),
    }
}

fn tools(setting: Option<&JsonValue>) -> Result<Option<Vec<JsonObject>>, InputTokensError> {
    match setting {
        None | Some(JsonValue::Null) => Ok(None),
        Some(value) => from_value(value.clone()).map_err(|error| InputTokensError::Conversion {
            message: format!("tools: {error}"),
        }),
    }
}
