use std::collections::BTreeMap;

use betterlite_core::api::fine_tuning_cancel_call::FineTuningCancelError;
use betterlite_core::api::fine_tuning_create::FineTuningCreateError;
use betterlite_core::api::fine_tuning_read::FineTuningReadError;
use betterlite_models::decisions::{Extra, Json};
use thiserror::Error;

use super::error::{FineTuningDispatchError, ResponseOrigin, WireResponse};
use super::provider_error::error_message;

const EXCEPTION: &str = "Exception";
const BAD_REQUEST: &str = "BadRequestError";
const RESPONSE_VALIDATION: &str = "APIResponseValidationError";
const UNSUPPORTED_BODY: &str = "Unsupported provider";
const UNSUPPORTED_MODEL: &str = "n/a";
const UNSUPPORTED_STATUS: u16 = 400;
// the messages the openai SDK raises when it cannot build the client LiteLLM asks it for
const OPENAI_KEY_MESSAGE: &str = "Missing credentials. Please pass an `api_key`, `workload_identity`, `admin_api_key`, or set the `OPENAI_API_KEY` or `OPENAI_ADMIN_KEY` environment variable.";
const AZURE_KEY_MESSAGE: &str = "Missing credentials. Please pass one of `api_key`, `azure_ad_token`, `azure_ad_token_provider`, or the `AZURE_OPENAI_API_KEY` or `AZURE_OPENAI_AD_TOKEN` environment variables.";
const AZURE_BASE_MESSAGE: &str = "Must provide one of the `base_url` or `azure_endpoint` arguments, or the `AZURE_OPENAI_ENDPOINT` environment variable";

// The error a fine-tuning call's own steps raised, before it becomes the class LiteLLM shows the caller.
#[derive(Debug, Error)]
pub enum TuningFailure {
    #[error(transparent)]
    Create(FineTuningCreateError<FineTuningDispatchError>),
    #[error(transparent)]
    Read(FineTuningReadError<FineTuningDispatchError>),
    #[error(transparent)]
    Cancel(FineTuningCancelError<FineTuningDispatchError>),
}

// What LiteLLM raises for a fine-tuning failure: one of its exception classes, or Python's own ValueError.
#[derive(Debug, Clone)]
pub enum FailureView {
    Class(RaisedClass),
    ValueError(String),
}

// A LiteLLM or openai exception class with the fields it keeps.
#[derive(Debug, Clone)]
pub struct RaisedClass {
    pub class: &'static str,
    pub message: String,
    pub status: Option<u16>,
    // None for a failure raised before any provider answer
    pub response: Option<ClassResponse>,
}

// The answer an exception class keeps beside its message.
#[derive(Debug, Clone)]
pub struct ClassResponse {
    pub body: Json,
    pub provider: Option<(ResponseOrigin, Box<WireResponse>)>,
    pub headers: BTreeMap<String, String>,
    // The provider and model when the exception names them.
    pub llm_provider: Option<String>,
    pub model: Option<String>,
}

impl ClassResponse {
    // OpenAI raises with the inner error dictionary. The Vertex HTTP error carries the whole response.
    #[must_use]
    pub fn sdk_fields(&self) -> Option<&Extra> {
        let (Some((ResponseOrigin::Sdk, _)), Json::Object(fields)) = (&self.provider, &self.body)
        else {
            return None;
        };
        let Json::Object(error) = fields.get("error").unwrap_or(&self.body) else {
            return None;
        };
        Some(error)
    }
}

// the class the openai SDK raises for a response status; 409 and the rest fall to APIError
#[must_use]
pub const fn class_for(status: u16) -> &'static str {
    match status {
        400 => BAD_REQUEST,
        401 => "AuthenticationError",
        403 => "PermissionDeniedError",
        404 => "NotFoundError",
        422 => "UnprocessableEntityError",
        429 => "RateLimitError",
        500..=599 => "InternalServerError",
        _ => "APIError",
    }
}

const fn plain(class: &'static str, message: String) -> FailureView {
    FailureView::Class(RaisedClass {
        class,
        message,
        status: None,
        response: None,
    })
}

// LiteLLM answers an unsupported provider with a BadRequestError that carries no provider response body
fn unsupported(provider: &str, message: String) -> FailureView {
    let response = ClassResponse {
        body: Json::Text(UNSUPPORTED_BODY.to_owned()),
        provider: None,
        headers: BTreeMap::new(),
        llm_provider: Some(provider.to_owned()),
        model: Some(UNSUPPORTED_MODEL.to_owned()),
    };
    FailureView::Class(RaisedClass {
        class: BAD_REQUEST,
        message,
        status: Some(UNSUPPORTED_STATUS),
        response: Some(response),
    })
}

// One place decides every fine-tuning failure's class, so the Python binding and the proxy routes cannot drift apart.
#[must_use]
pub fn failure_view(failure: &TuningFailure) -> FailureView {
    let message = failure.to_string();
    let wire = match failure {
        TuningFailure::Create(FineTuningCreateError::Unsupported { provider })
        | TuningFailure::Read(
            FineTuningReadError::UnsupportedList { provider }
            | FineTuningReadError::UnsupportedRetrieve { provider },
        )
        | TuningFailure::Cancel(FineTuningCancelError::Unsupported { provider }) => {
            return unsupported(provider, message);
        }
        TuningFailure::Create(
            FineTuningCreateError::Timeout(_) | FineTuningCreateError::Data(_),
        )
        | TuningFailure::Read(FineTuningReadError::Timeout(_))
        | TuningFailure::Cancel(FineTuningCancelError::Timeout(_)) => {
            return FailureView::ValueError(message);
        }
        TuningFailure::Read(FineTuningReadError::Decode(_) | FineTuningReadError::Page { .. }) => {
            return plain(RESPONSE_VALIDATION, message);
        }
        // a secret read that failed raises the generic class, as a config or encode failure does
        TuningFailure::Create(FineTuningCreateError::Secret(_))
        | TuningFailure::Read(FineTuningReadError::Secret(_))
        | TuningFailure::Cancel(FineTuningCancelError::Secret(_)) => {
            return plain(EXCEPTION, message);
        }
        TuningFailure::Create(FineTuningCreateError::Dispatch(source))
        | TuningFailure::Read(FineTuningReadError::Dispatch(source))
        | TuningFailure::Cancel(FineTuningCancelError::Dispatch(source)) => source,
    };
    dispatch_view(wire)
}

// the wire dispatch's own failures, which the Python binding also raises for its encode steps
#[must_use]
pub fn dispatch_view(error: &FineTuningDispatchError) -> FailureView {
    match error {
        FineTuningDispatchError::Provider {
            origin,
            status,
            body,
            wire,
            headers,
        } => provider_failure(*origin, *status, body, wire, headers),
        FineTuningDispatchError::MissingAzureBase => {
            FailureView::ValueError(AZURE_BASE_MESSAGE.to_owned())
        }
        // the openai SDK raises its own text for a client it cannot build
        FineTuningDispatchError::MissingOpenAiKey => {
            plain(EXCEPTION, OPENAI_KEY_MESSAGE.to_owned())
        }
        FineTuningDispatchError::MissingAzureKey => plain(EXCEPTION, AZURE_KEY_MESSAGE.to_owned()),
        FineTuningDispatchError::Transport { .. } => plain("APIConnectionError", error.to_string()),
        FineTuningDispatchError::Decode { .. } => plain(RESPONSE_VALIDATION, error.to_string()),
        FineTuningDispatchError::JobId(_) | FineTuningDispatchError::Base(_) => {
            FailureView::ValueError(error.to_string())
        }
        FineTuningDispatchError::Body { .. }
        | FineTuningDispatchError::Encode { .. }
        | FineTuningDispatchError::Url { .. }
        | FineTuningDispatchError::Header { .. }
        | FineTuningDispatchError::VertexCredentials { .. }
        | FineTuningDispatchError::VertexTuning { .. } => plain(EXCEPTION, error.to_string()),
    }
}

fn provider_failure(
    origin: ResponseOrigin,
    status: u16,
    body: &Json,
    wire: &WireResponse,
    headers: &BTreeMap<String, String>,
) -> FailureView {
    let (class, llm_provider) = match origin {
        ResponseOrigin::Sdk => (class_for(status), None),
        ResponseOrigin::Vertex => ("APIError", Some("vertex_ai".to_owned())),
    };
    let message = if let (ResponseOrigin::Vertex, Json::Text(text)) = (origin, body) {
        text.clone()
    } else {
        error_message(body)
    };
    FailureView::Class(RaisedClass {
        class,
        message,
        status: Some(status),
        response: Some(ClassResponse {
            body: body.clone(),
            provider: Some((origin, Box::new(wire.clone()))),
            headers: headers.clone(),
            llm_provider,
            model: None,
        }),
    })
}
