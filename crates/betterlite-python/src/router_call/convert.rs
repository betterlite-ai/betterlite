use std::collections::BTreeMap;

use betterlite_config::loader::ConfigError;
use betterlite_error::envelope::WireField;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::openai::{OpenaiSdkBody, sdk_body};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_attempts::targets::FallbackValidationError;
use betterlite_router::strategy_dispatch::error::StrategyDispatchError;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::{GenericRequest, error::GenericError};
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};
use indexmap::IndexMap;
use serde::Serialize;

use super::endpoints::request::prepare_args;

mod tests;

pub(crate) const REQUEST: &str = "request";
const BATCH_STREAM: &str = "a batch item cannot answer with a stream";
pub(crate) const OBJECT: &str = "a JSON object";
const STRING: &str = "a string";
const BOOLEAN: &str = "a boolean";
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
    Strategy(#[from] StrategyDispatchError),
    #[error("{0}")]
    Fallback(#[from] FallbackValidationError),
    #[error("{0}")]
    Config(#[source] Box<ConfigError>),
    #[error("invalid retry_policy.{}", .0.path())]
    RetryPolicy(#[from] serde_path_to_error::Error<serde_json::Error>),
}

pub(crate) fn object_text(
    text: &str,
    field: &'static str,
    expected: &'static str,
) -> Result<JsonObject, ConvertError> {
    let parsed: Json =
        serde_json::from_str(text).map_err(|source| ConvertError::Json { source })?;
    match parsed {
        Json::Object(fields) => Ok(fields),
        Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Null => {
            Err(ConvertError::Field { field, expected })
        }
    }
}

pub(crate) fn generic_request(text: &str) -> Result<GenericRequest, ConvertError> {
    let fields = object_text(text, REQUEST, OBJECT)?;
    let Some(call_type) = field::<TextValue>(&fields, "call_type")? else {
        return Err(ConvertError::Field {
            field: "call_type",
            expected: STRING,
        });
    };
    let mut args = field::<ObjectValue>(&fields, "args")?.unwrap_or_default();
    prepare_args(&call_type, &mut args)?;
    Ok(GenericRequest {
        call_type,
        args,
        logging: None,
        caller: None,
    })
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
    serde_json::to_string(&Json::List(items)).map_err(|source| ConvertError::Encode { source })
}

pub(crate) trait FieldValue {
    type Output;
    const EXPECTED: &'static str;

    fn parse(value: &Json) -> Option<Self::Output>;
}

macro_rules! json_field_value {
    ($name:ident, $output:ty, $expected:ident, $variant:ident, |$inner:ident| $convert:expr) => {
        pub(crate) struct $name;

        impl FieldValue for $name {
            type Output = $output;
            const EXPECTED: &'static str = $expected;

            fn parse(value: &Json) -> Option<Self::Output> {
                let Json::$variant($inner) = value else {
                    return None;
                };
                $convert
            }
        }
    };
}

json_field_value!(TextValue, String, STRING, Text, |text| Some(text.clone()));
json_field_value!(BooleanValue, bool, BOOLEAN, Bool, |flag| Some(*flag));
json_field_value!(NumberValue, f64, NUMBER, Number, |number| number.as_f64());
json_field_value!(ListValue, Vec<Json>, LIST, List, |items| Some(
    items.clone()
));
json_field_value!(ObjectValue, JsonObject, OBJECT, Object, |fields| {
    Some(fields.clone())
});

pub(crate) fn field<T>(
    map: &JsonObject,
    field: &'static str,
) -> Result<Option<T::Output>, ConvertError>
where
    T: FieldValue,
{
    match map.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => T::parse(value).map(Some).ok_or(ConvertError::Field {
            field,
            expected: T::EXPECTED,
        }),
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sdk_body: Option<OpenaiSdkBody>,
    pub(crate) headers: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) response_headers: Option<IndexMap<String, String>>,
    pub(crate) num_retries: Option<i64>,
    pub(crate) max_retries: Option<i64>,
}

impl NativeErrorPayload {
    pub(super) fn from_endpoint_error(error: &GenericError, direct_sdk: bool) -> Self {
        if direct_sdk {
            Self::from_sdk_error(error)
        } else {
            Self::from_generic_error(error)
        }
    }

    #[must_use]
    pub(crate) fn plain(kind: &str, message: String) -> Self {
        Self {
            kind: kind.to_owned(),
            message,
            status_code: None,
            llm_provider: None,
            model: None,
            body: None,
            sdk_body: None,
            headers: BTreeMap::new(),
            response_headers: None,
            num_retries: None,
            max_retries: None,
        }
    }

    #[must_use]
    pub(crate) fn from_router_error(error: &RouterError) -> Self {
        // LiteLLM raises the original exception of a mid-stream fallback envelope in its place.
        let class = error.original.as_deref().unwrap_or(&error.class);
        let mut payload = Self::of_class(class, error.num_retries);
        if let ErrorClass::RateLimit(details) = class
            && details.context.body_type.is_none()
            && details.context.body_param.is_none()
            && details.context.body_code.is_none()
        {
            payload.body = None;
        }
        payload.with_response_headers(error.response_headers.as_deref())
    }

    #[must_use]
    pub(crate) fn from_generic_error(error: &GenericError) -> Self {
        match error {
            GenericError::UnknownCallType(_) => Self::plain(VALUE_ERROR, error.to_string()),
            GenericError::Failed(failure) => Self::of_class(&failure.cause.class(), None)
                .with_response_headers(failure.response_headers.as_deref()),
        }
    }

    #[must_use]
    pub(crate) fn from_sdk_error(error: &GenericError) -> Self {
        let mut payload = Self::from_generic_error(error);
        if payload.response_headers.is_some() {
            payload.sdk_body = sdk_body(&error.class());
        }
        payload
    }

    fn with_response_headers(mut self, headers: Option<&ResponseHeaders>) -> Self {
        self.response_headers = headers.map(|fields| fields.0.clone());
        self
    }

    fn of_class(class: &ErrorClass, num_retries: Option<i64>) -> Self {
        if matches!(class, ErrorClass::Unclassified(details) if details.body_type.as_deref() == Some(VALUE_ERROR))
        {
            return Self::plain(VALUE_ERROR, class_message(class));
        }
        let metadata = class.metadata();
        let mut fields = JsonObject::new();
        if let WireField::Text(kind) = metadata.error_type {
            fields.insert("type".to_owned(), Json::Text(kind));
        }
        if let WireField::Text(param) = metadata.param {
            fields.insert("param".to_owned(), Json::Text(param));
        }
        if let Some(code) = metadata.openai_code {
            fields.insert("code".to_owned(), Json::Text(code));
        }
        let message = class_message(class);
        let body = (!fields.is_empty()).then(|| {
            fields.insert("message".to_owned(), Json::Text(message.clone()));
            Json::Object(fields)
        });
        let mut headers = BTreeMap::new();
        if let ErrorClass::RateLimit(details) = class {
            headers.clone_from(&details.headers);
        }
        Self {
            kind: class_name(class).to_owned(),
            message,
            status_code: class_status(class),
            llm_provider: metadata.provider,
            model: metadata.model,
            body,
            sdk_body: None,
            headers,
            response_headers: None,
            num_retries: num_retries.or_else(|| metadata.retry.num_retries.map(i64::from)),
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
