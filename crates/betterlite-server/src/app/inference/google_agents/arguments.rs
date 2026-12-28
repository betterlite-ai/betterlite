use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::Number;

use crate::messages_call::{CallFailure, MessagesCallError};

const BAD_REQUEST: u16 = 400;
const INVALID_REQUEST: &str = "invalid_request_error";

// acreate(**data) and the item functions bind these by name; every other key lands in **kwargs in the order it came
#[derive(Deserialize)]
pub(super) struct AgentArguments {
    pub(super) name: Option<Json>,
    pub(super) base_agent: Option<String>,
    pub(super) instructions: Option<String>,
    pub(super) base_environment: Option<Json>,
    pub(super) custom_llm_provider: Option<String>,
    pub(super) extra_headers: Option<BTreeMap<String, String>>,
    pub(super) extra_body: Option<IndexMap<String, Json>>,
    // a Number, since the workspace's arbitrary_precision breaks f64 under flatten
    pub(super) timeout: Option<Number>,
    #[serde(flatten)]
    pub(super) kwargs: IndexMap<String, Json>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ArgumentError {
    #[error("invalid agent argument at {0}")]
    Shape(#[source] Box<serde_path_to_error::Error<serde_json::Error>>),
    #[error("name is a required string argument")]
    Name,
    #[error("timeout must be a non-negative number of seconds")]
    Timeout,
}

impl AgentArguments {
    pub(super) fn bind(data: JsonMap) -> Result<Self, ArgumentError> {
        serde_path_to_error::deserialize(JsonValue::Object(data))
            .map_err(|error| ArgumentError::Shape(Box::new(error)))
    }

    // acreate's name has no default; the item routes always carry the path name
    pub(super) fn text_name(&self) -> Result<&str, ArgumentError> {
        match &self.name {
            Some(Json::Text(name)) => Ok(name),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => Err(ArgumentError::Name),
        }
    }

    pub(super) fn timeout(&self) -> Result<Option<Duration>, ArgumentError> {
        let Some(seconds) = &self.timeout else {
            return Ok(None);
        };
        let duration = seconds
            .as_f64()
            .and_then(|value| Duration::try_from_secs_f64(value).ok())
            .ok_or(ArgumentError::Timeout)?;
        Ok(Some(duration))
    }
}

// a bad argument is the caller's 400 naming the field, where LiteLLM's TypeError would answer a 500
impl From<ArgumentError> for MessagesCallError {
    fn from(error: ArgumentError) -> Self {
        let param = match &error {
            ArgumentError::Shape(shape) => shape.path().to_string(),
            ArgumentError::Name => "name".to_owned(),
            ArgumentError::Timeout => "timeout".to_owned(),
        };
        Self::Call(Box::new(CallFailure {
            status: Some(BAD_REQUEST),
            message: error.to_string(),
            error_type: Some(INVALID_REQUEST.to_owned()),
            param: Some(param),
            headers: BTreeMap::new(),
            timeout: None,
            cooldown: None,
            provider_headers: None,
        }))
    }
}
