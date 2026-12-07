use std::collections::BTreeMap;

use betterlite_core::api::response_id_traversal::metadata::AffinityMetadata;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create::error::CreateFailure;
use betterlite_core::api::responses_create_http::config::Params;
use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_core::api::responses_routes::public_dispatch::{PublicSignature, public_request};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_sdk::mcp_loop::convert::McpServerSettings;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

mod tests;

// The payload B6040's to_call_payload writes: the named parameters, the forwarded kwargs and the flags only Rust reads.
#[derive(Debug, Deserialize)]
pub(crate) struct CallPayload {
    request: BTreeMap<String, JsonValue>,
    #[serde(default)]
    trusted: BTreeMap<String, JsonValue>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ConvertError {
    #[error("the responses payload is not valid JSON: {source}")]
    Json {
        #[source]
        source: serde_json::Error,
    },
    #[error("the responses request is malformed: {message}")]
    Request { message: String },
}

impl CallPayload {
    // public_request binds the named parameters; the trusted flags are the kwargs only the native side reads
    pub(crate) fn read(text: &str) -> Result<ResponsesCreateCall, ConvertError> {
        let payload: Self =
            serde_json::from_str(text).map_err(|source| ConvertError::Json { source })?;
        let projection =
            public_request(PublicSignature::Sync, &[], &payload.request).map_err(|error| {
                ConvertError::Request {
                    message: format!("{error:?}"),
                }
            })?;
        let mut call = projection
            .create_call()
            .map_err(|error| ConvertError::Request {
                message: format!("{error:?}"),
            })?;
        for (name, value) in &payload.trusted {
            call.kwargs.insert(name.clone(), value.clone());
        }
        Ok(call)
    }
}

// The session settings text: the module-level values a call reads at call time, and an environment a test pins.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct SessionWire {
    pub(crate) environment: Option<BTreeMap<String, String>>,
    pub(crate) api_key: Option<SecretString>,
    pub(crate) api_base: Option<String>,
    pub(crate) openai_key: Option<SecretString>,
    pub(crate) drop_params: bool,
    pub(crate) reasoning_auto_summary: bool,
    pub(crate) mcp_servers: BTreeMap<String, McpServerSettings>,
}

// The JSON text a NativeResponsesError carries, in the keys B5659 lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ErrorPayload {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) message: String,
    pub(crate) status_code: Option<u16>,
    pub(crate) llm_provider: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) headers: BTreeMap<String, String>,
}

impl ErrorPayload {
    pub(crate) fn from_create(failure: &CreateFailure, provider: &str, model: &str) -> Self {
        Self {
            kind: failure.class.to_owned(),
            message: failure.message.clone(),
            status_code: Some(failure.status),
            llm_provider: Some(provider.to_owned()),
            model: Some(model.to_owned()),
            headers: BTreeMap::new(),
        }
    }

    pub(crate) fn from_message(
        class: &str,
        message: String,
        status_code: u16,
        provider: &str,
        model: &str,
    ) -> Self {
        Self {
            kind: class.to_owned(),
            message,
            status_code: Some(status_code),
            llm_provider: Some(provider.to_owned()),
            model: Some(model.to_owned()),
            headers: BTreeMap::new(),
        }
    }

    // A class a stream event or an early end raised, named as exception_type's local exception names it.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn from_class(class: &ErrorClass, setup: &StreamSetup) -> Self {
        Self {
            kind: class_name(class).to_owned(),
            message: class_message(class),
            status_code: Some(class.metadata().status_code),
            llm_provider: Some(setup.custom_llm_provider.clone()),
            model: Some(setup.model.clone()),
            headers: BTreeMap::new(),
        }
    }
}

#[cfg_attr(test, mutants::skip)]
const fn class_name(class: &ErrorClass) -> &'static str {
    match class {
        ErrorClass::Authentication(_) => "AuthenticationError",
        ErrorClass::NotFound(_) => "NotFoundError",
        ErrorClass::PermissionDenied(_) => "PermissionDeniedError",
        ErrorClass::BadRequest(_) => "BadRequestError",
        ErrorClass::UnprocessableEntity(_) => "UnprocessableEntityError",
        ErrorClass::Timeout(_) => "Timeout",
        ErrorClass::RateLimit(_) => "RateLimitError",
        ErrorClass::BudgetExceeded(_) => "BudgetExceededError",
        ErrorClass::ContextWindowExceeded(_) => "ContextWindowExceededError",
        ErrorClass::ContentPolicyViolation(_) => "ContentPolicyViolationError",
        ErrorClass::ServiceUnavailable(_) => "ServiceUnavailableError",
        ErrorClass::BadGateway(_) => "BadGatewayError",
        ErrorClass::InternalServer(_) => "InternalServerError",
        ErrorClass::ApiConnection(_) => "APIConnectionError",
        ErrorClass::ApiResponseValidation(_) => "APIResponseValidationError",
        ErrorClass::JsonSchemaValidation(_) => "JSONSchemaValidationError",
        ErrorClass::UnsupportedParams(_) => "UnsupportedParamsError",
        ErrorClass::GuardrailRaised(_) => "GuardrailRaisedException",
        ErrorClass::MidStreamFallback(_) => "MidStreamFallbackError",
        ErrorClass::Api(_) | ErrorClass::Unclassified(_) => "APIError",
    }
}

// A buffered answer travels as the response and the hidden params LiteLLM stamps beside it.
#[derive(Serialize)]
pub(crate) struct ResponseAnswer<'answer> {
    pub(crate) response: &'answer ResponsesApiResponse,
    pub(crate) hidden_params: &'answer HiddenParams,
}

#[derive(Serialize)]
pub(crate) struct RawAnswer<'answer> {
    pub(crate) response: &'answer RawValue,
    pub(crate) hidden_params: BTreeMap<String, JsonValue>,
}

// The typed stream answer re-reads the rewritten litellm_metadata, which an absent map leaves empty.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn affinity(params: Option<&Params>) -> Result<AffinityMetadata, ResponseRewriteError> {
    match params {
        Some(found) => transcode(found),
        None => Ok(AffinityMetadata::default()),
    }
}

// The event type a stream chunk names, empty when it carries none.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn event_kind(value: &Json) -> String {
    match value {
        Json::Object(fields) => match fields.get("type") {
            Some(Json::Text(kind)) => kind.clone(),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => String::new(),
        },
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            String::new()
        }
    }
}
