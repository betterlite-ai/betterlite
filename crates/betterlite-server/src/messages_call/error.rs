use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;

use super::steps::CallStepError;
use crate::route_read_through::ModelNotFoundCause;

#[derive(Debug, Clone, PartialEq)]
pub struct CallFailure {
    pub status: Option<u16>,
    pub message: String,
    pub error_type: Option<String>,
    pub param: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub timeout: Option<f64>,
    pub cooldown: Option<f64>,
    // the provider's response headers, which the answer falls back to when the failure has no headers of its own
    pub provider_headers: Option<Box<ResponseHeaders>>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct Context {
    pub status: u16,
    pub message: String,
}

#[derive(Debug, thiserror::Error)]
pub enum MessagesCallError {
    #[error(transparent)]
    Steps(#[from] CallStepError),
    #[error("{}", .0.message)]
    Call(Box<CallFailure>),
    #[error(transparent)]
    Context(#[from] Context),
    #[error("litellm.PermissionDeniedError: Model is blocked")]
    Blocked,
    #[error("model is a required field")]
    MissingModel,
    #[error(transparent)]
    NotFound(#[from] ProxyModelNotFoundError),
    #[error("user_config is not supported on /v1/messages")]
    UserConfig,
}

impl MessagesCallError {
    #[must_use]
    pub fn status(&self) -> u16 {
        match self {
            Self::Steps(
                CallStepError::MissingParam { .. } | CallStepError::MockParamsDisabled { .. },
            )
            | Self::MissingModel
            | Self::NotFound(_)
            | Self::UserConfig => 400,
            Self::Call(failure) => failure.status.unwrap_or(500),
            Self::Context(context) => context.status,
            Self::Blocked => 403,
        }
    }

    #[must_use]
    pub fn http_detail(&self) -> Option<JsonValue> {
        match self {
            Self::Steps(CallStepError::MockParamsDisabled { .. }) => {
                Some(error_body(self.to_string().as_str()))
            }
            Self::NotFound(not_found) => Some(error_body(not_found.detail.error.as_str())),
            Self::Steps(CallStepError::MissingParam { .. })
            | Self::Call(_)
            | Self::Context(_)
            | Self::Blocked
            | Self::MissingModel
            | Self::UserConfig => None,
        }
    }
}

fn error_body(message: &str) -> JsonValue {
    let mut detail = JsonMap::new();
    detail.insert("error".to_owned(), JsonValue::String(message.to_owned()));
    JsonValue::Object(detail)
}

impl ModelNotFoundCause for MessagesCallError {
    fn model_not_found(&self) -> Option<&ProxyModelNotFoundError> {
        match self {
            Self::NotFound(error) => Some(error),
            Self::Steps(_)
            | Self::Call(_)
            | Self::Context(_)
            | Self::Blocked
            | Self::MissingModel
            | Self::UserConfig => None,
        }
    }
}
