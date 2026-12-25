use std::collections::BTreeMap;

use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{class_name, class_status, plain_error};
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};
use serde::Serialize;

mod tests;

pub(crate) const REQUEST: &str = "request";
const BATCH_STREAM: &str = "a batch item cannot answer with a stream";
const OBJECT: &str = "a JSON object";
const STRING: &str = "a string";
const BOOLEAN: &str = "a boolean";
const INTEGER: &str = "an integer";
const NUMBER: &str = "a number";
const LIST: &str = "a list";
pub(crate) const VALUE_ERROR: &str = "ValueError";

// A native text or answer that did not convert: never a panic across the boundary.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ConvertError {
    #[error("the native request text is not JSON: {source}")]
    Json {
        #[source]
        source: serde_json::Error,
    },
    #[error("the answer could not be written as JSON: {source}")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
    #[error("the {field} value must be {expected}")]
    Field {
        field: &'static str,
        expected: &'static str,
    },
    #[error("the router does not know the setting '{0}'")]
    UnknownSetting(String),
    #[error("{0}")]
    Settings(String),
}

pub(crate) fn encode(body: &Json) -> Result<String, ConvertError> {
    serde_json::to_string(body).map_err(|source| ConvertError::Encode { source })
}

pub(crate) fn request_map(text: &str) -> Result<RequestMap, ConvertError> {
    let parsed: Json =
        serde_json::from_str(text).map_err(|source| ConvertError::Json { source })?;
    let Json::Object(fields) = parsed else {
        return Err(ConvertError::Field {
            field: REQUEST,
            expected: OBJECT,
        });
    };
    Ok(fields)
}

pub(crate) fn generic_request(text: &str) -> Result<GenericRequest, ConvertError> {
    let fields = request_map(text)?;
    let Some(call_type) = text_field(&fields, "call_type")? else {
        return Err(ConvertError::Field {
            field: "call_type",
            expected: STRING,
        });
    };
    let args = object_field(&fields, "args")?.unwrap_or_default();
    Ok(GenericRequest { call_type, args })
}

pub(crate) fn batch_answer(
    answers: &[Result<AsyncAnswer, RouterError>],
) -> Result<String, ConvertError> {
    let mut items = Vec::with_capacity(answers.len());
    for answer in answers {
        match answer {
            Ok(AsyncAnswer::Response(body)) => items.push(body.as_ref().clone()),
            Ok(AsyncAnswer::Stream(_stream)) => {
                let payload = NativeErrorPayload::plain(VALUE_ERROR, String::from(BATCH_STREAM));
                items.push(payload.error_item()?);
            }
            Err(error) => {
                items.push(NativeErrorPayload::from_router_error(error).error_item()?);
            }
        }
    }
    encode(&Json::List(items))
}

pub(crate) fn text_field(
    map: &JsonObject,
    field: &'static str,
) -> Result<Option<String>, ConvertError> {
    match map.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(ConvertError::Field {
                field,
                expected: STRING,
            })
        }
    }
}

pub(crate) fn boolean_field(
    map: &JsonObject,
    field: &'static str,
) -> Result<Option<bool>, ConvertError> {
    match map.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(flag)) => Ok(Some(*flag)),
        Some(Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Err(ConvertError::Field {
                field,
                expected: BOOLEAN,
            })
        }
    }
}

pub(crate) fn integer_field(
    map: &JsonObject,
    field: &'static str,
) -> Result<Option<i64>, ConvertError> {
    match map.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Number(number)) => match number.as_i64() {
            Some(value) => Ok(Some(value)),
            None => Err(ConvertError::Field {
                field,
                expected: INTEGER,
            }),
        },
        Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Err(ConvertError::Field {
                field,
                expected: INTEGER,
            })
        }
    }
}

pub(crate) fn number_field(
    map: &JsonObject,
    field: &'static str,
) -> Result<Option<f64>, ConvertError> {
    match map.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Number(number)) => match number.as_f64() {
            Some(value) => Ok(Some(value)),
            None => Err(ConvertError::Field {
                field,
                expected: NUMBER,
            }),
        },
        Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Err(ConvertError::Field {
                field,
                expected: NUMBER,
            })
        }
    }
}

pub(crate) fn list_field(
    map: &JsonObject,
    field: &'static str,
) -> Result<Option<Vec<Json>>, ConvertError> {
    match map.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::List(items)) => Ok(Some(items.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            Err(ConvertError::Field {
                field,
                expected: LIST,
            })
        }
    }
}

pub(crate) fn object_field(
    map: &JsonObject,
    field: &'static str,
) -> Result<Option<JsonObject>, ConvertError> {
    match map.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Object(fields)) => Ok(Some(fields.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            Err(ConvertError::Field {
                field,
                expected: OBJECT,
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct NativeErrorPayload {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) message: String,
    pub(crate) status_code: Option<u16>,
    pub(crate) llm_provider: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) body: Option<Json>,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) num_retries: Option<i64>,
    pub(crate) max_retries: Option<i64>,
}

impl NativeErrorPayload {
    #[must_use]
    pub(crate) fn plain(kind: &str, message: String) -> Self {
        Self {
            kind: kind.to_owned(),
            message,
            status_code: None,
            llm_provider: None,
            model: None,
            body: None,
            headers: BTreeMap::new(),
            num_retries: None,
            max_retries: None,
        }
    }

    #[must_use]
    pub(crate) fn from_router_error(error: &RouterError) -> Self {
        // LiteLLM raises the original exception of a mid-stream fallback envelope in its place.
        let class = error.original.as_deref().unwrap_or(&error.class);
        Self::of_class(class, error.num_retries)
    }

    #[must_use]
    pub(crate) fn from_generic_error(error: &GenericError) -> Self {
        match error {
            GenericError::UnknownCallType(call_type) => Self::plain(
                VALUE_ERROR,
                format!("no executor is registered for the call type {call_type}"),
            ),
            GenericError::Failed(failure) => {
                let class = match &failure.cause {
                    FailureCause::Class(class)
                    | FailureCause::Messages { class, .. }
                    | FailureCause::Hop { class, .. } => class.clone(),
                    FailureCause::Passthrough(error) => plain_error(&error.to_string()),
                    FailureCause::Argument { key, expected } => {
                        plain_error(&format!("the {key} argument is not {expected}"))
                    }
                };
                Self::of_class(&class, None)
            }
        }
    }

    fn of_class(class: &ErrorClass, num_retries: Option<i64>) -> Self {
        let metadata = class.metadata();
        let mut headers = BTreeMap::new();
        if let ErrorClass::RateLimit(details) = class {
            headers.clone_from(&details.headers);
        }
        Self {
            kind: class_name(class).to_owned(),
            message: class_message(class),
            status_code: class_status(class),
            llm_provider: metadata.provider,
            model: metadata.model,
            body: None,
            headers,
            num_retries,
            max_retries: metadata.retry.max_retries.map(i64::from),
        }
    }

    // A failed batch item is the payload object with "error" set, not an exception for the whole call.
    pub(crate) fn error_item(&self) -> Result<Json, ConvertError> {
        let text = serde_json::to_string(self).map_err(|source| ConvertError::Encode { source })?;
        let parsed: Json =
            serde_json::from_str(&text).map_err(|source| ConvertError::Json { source })?;
        let Json::Object(mut fields) = parsed else {
            return Err(ConvertError::Field {
                field: "the error item",
                expected: OBJECT,
            });
        };
        fields.insert(String::from("error"), Json::Bool(true));
        Ok(Json::Object(fields))
    }
}
